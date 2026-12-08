//! The generator, from hand-written IR: one test per rule of the model that
//! the corpus does not pin down on its own (`docs/model.md`). Each asserts a
//! verdict the rule decides, so a test fails when the rule stops holding.

use std::collections::BTreeSet;

use anabasis::check::report::PlaceFinding;
use anabasis::check::{self, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::Ir;
use serde_json::{Value, json};

fn at(line: u32) -> String {
    format!("src/doc.ts:{line}:1")
}

/// One entity `Doc`: NEW, OPEN, DONE, VOID; DONE and VOID are terminal.
fn ir(generated: &[&str], processes: Vec<Value>) -> Ir {
    let states: Vec<Value> = ["NEW", "OPEN", "DONE", "VOID"]
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"name": s, "at": format!("prisma/schema.prisma:{}:3", i + 2)}))
        .collect();
    let value = json!({
        "ir": 6,
        "entities": [{
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "NEW",
            "terminal": ["DONE", "VOID"],
            "generated": generated,
            "states": states,
        }],
        "processes": processes,
        "transition_tables": [],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn process(id: &str, line: u32, body: Vec<Value>) -> Value {
    json!({
        "id": id,
        "trigger": {"kind": "http", "route": format!("POST /{id}")},
        "at": at(line),
        "body": body,
    })
}

fn create(line: u32) -> Value {
    json!({"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(line)})
}

fn create_as(status: &str, line: u32) -> Value {
    json!({"op": "create", "entity": "Doc", "status": status, "at": at(line)})
}

fn read(bind: &str, row: &str, line: u32) -> Value {
    json!({"op": "read", "entity": "Doc", "row": {"id": row}, "where": "any", "bind": bind,
           "on_no_match": "throw", "at": at(line)})
}

fn write(row: Value, filter: Value, to: &str, line: u32) -> Value {
    json!({"op": "write", "entity": "Doc", "row": row, "where": filter, "to": to,
           "on_no_match": "noop", "at": at(line)})
}

fn by_id(name: &str) -> Value {
    json!({"id": name})
}

fn guard_throw(bind: &str, allowed: &[&str], line: u32) -> Value {
    json!({"op": "if", "cond": {"status": bind, "not_in": allowed}, "at": at(line),
           "then": [{"op": "throw", "at": at(line + 1)}]})
}

fn tx(isolation: &str, line: u32, body: Vec<Value>) -> Value {
    json!({"op": "transaction", "isolation": isolation, "at": at(line), "body": body})
}

fn run(ir: &Ir, checker: Checker) -> Report {
    check::check(
        ir,
        &Options {
            checker,
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

/// The report from everystate, after checking that TLC (when configured)
/// finds the same thing.
fn check(ir: &Ir) -> Report {
    let report = run(ir, Checker::everystate());
    match Checker::tlc() {
        Ok(tlc) => {
            let reference = run(ir, tlc);
            for promise in Promise::ALL {
                assert_eq!(
                    (reference.verdict(promise), offending(&reference, promise)),
                    (report.verdict(promise), offending(&report, promise)),
                    "{promise}: TLC (left) and everystate (right) disagree"
                );
            }
            let states = |r: &Report| r.entities.iter().map(|e| e.states).collect::<Vec<_>>();
            assert_eq!(states(&reference), states(&report), "state counts differ");
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    report
}

/// `(line, "FROM -> TO")` of each offending transition of `promise`.
fn offending(report: &Report, promise: Promise) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for e in &report.entities {
        for p in e.promises.iter().filter(|p| p.promise == promise) {
            for f in p.per_place() {
                match f {
                    PlaceFinding::Write {
                        at, transitions, ..
                    } => {
                        for t in transitions {
                            out.push((at.line, format!("{} -> {}", t.from, t.to)));
                        }
                    }
                    PlaceFinding::Unguarded { at, .. } => out.push((at.line, String::new())),
                    PlaceFinding::State { state, .. } => out.push((0, state.to_owned())),
                }
            }
        }
    }
    out.sort();
    out
}

/// A transaction writes VOID, runs one more statement (where others can
/// interleave) and always rolls back. Another process acts only on a VOID it
/// read: it never can, since nobody sees an uncommitted write but its
/// transaction.
#[test]
fn an_uncommitted_write_is_seen_by_its_transaction_only() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.tryVoid",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        write(by_id("id"), json!("any"), "VOID", 12),
                        read("again", "id", 13),
                        json!({"op": "throw", "at": at(14)}),
                    ],
                )],
            ),
            process(
                "Doc.reopenVoid",
                20,
                vec![
                    read("doc", "id", 21),
                    guard_throw("doc", &["VOID"], 22),
                    write(by_id("id"), json!("any"), "OPEN", 24),
                ],
            ),
            // The same, under the row lock: it reads what the last holder
            // left, which after a rollback is the committed status again.
            process(
                "Doc.lockedReopenVoid",
                30,
                vec![tx(
                    "read_committed",
                    31,
                    vec![
                        json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "id"},
                               "at": at(32)}),
                        read("doc", "id", 33),
                        guard_throw("doc", &["VOID"], 34),
                        write(by_id("id"), json!("any"), "OPEN", 36),
                    ],
                )],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::NoStaleTransition),
        vec![],
        "{}",
        check::report::render(&report)
    );
    // The reader never writes: nothing ever leaves NEW but the rolled-back write.
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![],
        "{}",
        check::report::render(&report)
    );
}

fn read_then_write(isolation: &str) -> Ir {
    ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.open",
                10,
                vec![write(by_id("id"), json!({"in": ["NEW"]}), "OPEN", 11)],
            ),
            process(
                "Doc.finish",
                20,
                vec![tx(
                    isolation,
                    21,
                    vec![
                        read("doc", "id", 22),
                        guard_throw("doc", &["OPEN"], 23),
                        write(by_id("id"), json!("any"), "DONE", 25),
                    ],
                )],
            ),
            process(
                "Doc.void",
                30,
                vec![tx(
                    isolation,
                    31,
                    vec![
                        read("doc", "id", 32),
                        guard_throw("doc", &["NEW", "OPEN"], 33),
                        write(by_id("id"), json!("any"), "VOID", 35),
                    ],
                )],
            ),
        ],
    )
}

/// Read, test, write: racy at READ COMMITTED, one atomic step at
/// SERIALIZABLE.
#[test]
fn a_serializable_transaction_is_one_step() {
    let racy = check(&read_then_write("read_committed"));
    assert_eq!(
        offending(&racy, Promise::TerminalIsFinal),
        vec![(25, "VOID -> DONE".into()), (35, "DONE -> VOID".into())],
        "{}",
        check::report::render(&racy)
    );
    let atomic = check(&read_then_write("serializable"));
    for promise in [Promise::TerminalIsFinal, Promise::NoStaleTransition] {
        assert_eq!(
            atomic.verdict(promise),
            Verdict::Holds,
            "{promise}\n{}",
            check::report::render(&atomic)
        );
    }
}

/// A loop over `findMany({ status: OPEN })` that writes each row without
/// reading it again acts on what the listing said, which may be stale.
#[test]
fn a_loop_element_was_tested_by_the_filter_that_listed_it() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create_as("OPEN", 2)]),
            process(
                "Doc.void",
                10,
                vec![write(by_id("id"), json!({"in": ["OPEN"]}), "VOID", 11)],
            ),
            process(
                "Doc.finishAll",
                20,
                vec![
                    json!({"op": "read_many", "entity": "Doc", "where": {"in": ["OPEN"]},
                           "bind": "due", "at": at(21)}),
                    json!({"op": "for_each", "source": "due", "bind": "due[]", "at": at(22),
                           "body": [write(by_id("due[].id"), json!("any"), "DONE", 23)]}),
                ],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::NoStaleTransition),
        vec![(23, "VOID -> DONE".into())],
        "{}",
        check::report::render(&report)
    );
}

/// Code the extractor cannot follow may write anything: every promise that
/// speaks of transitions may break there.
#[test]
fn havoc_may_break_every_transition_promise_where_it_is() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.unknown",
                10,
                vec![json!({"op": "havoc", "entity": "Doc", "at": at(11)})],
            ),
        ],
    );
    let report = check(&ir);
    for promise in [
        Promise::TerminalIsFinal,
        Promise::TransitionIsGuarded,
        Promise::NoStaleTransition,
    ] {
        assert_eq!(report.verdict(promise), Verdict::Violated, "{promise}");
        assert!(
            offending(&report, promise)
                .iter()
                .all(|(line, _)| *line == 11),
            "{promise}: {:?}",
            offending(&report, promise)
        );
    }
    assert_eq!(report.verdict(Promise::NoDeadState), Verdict::Holds);
}

/// A write summary (`void` work, `docs/model.md`, "Write summaries") is a
/// havoc of the entity in a model that reads one of its fields, and nothing
/// in one that reads none. Seen failing with every summary left out: the
/// summary of `status` held all three promises.
#[test]
fn a_write_summary_breaks_only_the_promises_on_what_it_writes() {
    let with = |fields: &[&str]| {
        ir(
            &["id"],
            vec![
                process("Doc.create", 1, vec![create(2)]),
                process(
                    "Doc.close",
                    5,
                    vec![write(
                        by_id("id"),
                        json!({"in": ["NEW", "OPEN"]}),
                        "DONE",
                        6,
                    )],
                ),
                process(
                    "Doc.notify",
                    10,
                    vec![json!({"op": "havoc", "entity": "Doc", "fields": fields, "at": at(11)})],
                ),
            ],
        )
    };
    // A field the IR does not track, or none: the status model reads neither.
    for fields in [&["notifiedAt"][..], &[]] {
        let report = check(&with(fields));
        for promise in [
            Promise::TerminalIsFinal,
            Promise::TransitionIsGuarded,
            Promise::NoStaleTransition,
        ] {
            assert_eq!(
                report.verdict(promise),
                Verdict::Holds,
                "{fields:?} {promise}"
            );
        }
    }
    let report = check(&with(&["status"]));
    for promise in [
        Promise::TerminalIsFinal,
        Promise::TransitionIsGuarded,
        Promise::NoStaleTransition,
    ] {
        assert_eq!(report.verdict(promise), Verdict::Violated, "{promise}");
        assert!(
            offending(&report, promise)
                .iter()
                .all(|(line, _)| *line == 11),
            "{promise}: {:?}",
            offending(&report, promise)
        );
    }
}

/// `n` processes that only run code the extractor cannot follow on `Doc`,
/// at lines 100, 110, ..., next to a create and a guarded close.
fn havoc_only_ir(n: u32) -> Ir {
    havoc_only_ir_with(n, |line| {
        vec![json!({"op": "havoc", "entity": "Doc", "at": at(line + 1)})]
    })
}

/// [`havoc_only_ir`], each process running `body(line)`.
fn havoc_only_ir_with(n: u32, body: impl Fn(u32) -> Vec<Value>) -> Ir {
    let mut processes = vec![
        process("Doc.create", 1, vec![create(2)]),
        process(
            "Doc.close",
            3,
            vec![write(by_id("id"), json!({"in": ["OPEN"]}), "DONE", 4)],
        ),
    ];
    for i in 0..n {
        let line = 100 + 10 * i;
        processes.push(process(&format!("Legacy.run{i}"), line, body(line)));
    }
    ir(&["id"], processes)
}

/// `steps` times: code the extractor cannot follow, under a test it cannot
/// read, then a throw under another such test (lines `line + 1`,
/// `line + 2`, ...), the shape of a real handler around calls it cannot
/// follow.
fn opaque_steps(line: u32, steps: u32) -> Vec<Value> {
    (0..steps)
        .flat_map(|j| {
            let l = line + 1 + 3 * j;
            [
                json!({"op": "if", "cond": "opaque", "at": at(l), "then": [
                    {"op": "havoc", "entity": "Doc", "at": at(l + 1)}
                ], "otherwise": []}),
                json!({"op": "if", "cond": "opaque", "at": at(l + 2), "then": [
                    {"op": "throw", "at": at(l + 2)}
                ], "otherwise": []}),
            ]
        })
        .collect()
}

/// A test the model cannot read leaves no mark on a step, so the ways past
/// it are one (`docs/model.md`, "Paths"): the steps of a process grow with
/// the square of its statements, not with 2 to the number of such tests.
/// Seen failing with the opaque tests kept in the steps: 4,853 steps with 8
/// havocs, 110,577 with 12 (the bound below is 1,000).
#[test]
fn tests_the_model_cannot_read_do_not_multiply_the_steps() {
    let steps = |n: u32| {
        let ir = ir(
            &["id"],
            vec![process("Legacy.run", 100, opaque_steps(100, n))],
        );
        let model = check::model::compile(
            &ir,
            &ir.entities[0],
            check::DEFAULT_INSTANCES,
            check::DEFAULT_VALUES,
            check::model::Target::Status,
            1,
        );
        model.procs.iter().map(|p| p.actions.len()).sum::<usize>()
    };
    let (eight, twelve) = (steps(8), steps(12));
    assert!(
        twelve < 1_000,
        "{eight} steps with 8 havocs, {twelve} with 12"
    );
    // Still every havoc, each where it is, and the throws after them.
    let report = check(&havoc_only_ir_with(1, |line| opaque_steps(line, 3)));
    let lines: BTreeSet<u32> = offending(&report, Promise::NoStaleTransition)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    assert_eq!(lines, BTreeSet::from([102, 105, 108]));
}

/// Havoc-only processes that may also throw run as one too: a throw outside
/// a transaction only ends the run. The model does not grow with their
/// number, and every place is reported with a trace that ends in its own
/// process. Seen failing without the throw in `havoc_only`: 36 states with
/// one process, 216 with two, and no end in 25 minutes with six.
#[test]
fn havoc_only_processes_that_throw_run_as_one() {
    let body = |line| opaque_steps(line, 2);
    let states = |n: u32| check(&havoc_only_ir_with(n, body)).entities[0].states;
    assert_eq!(states(2), states(6));
    let report = check(&havoc_only_ir_with(3, body));
    let mut seen = BTreeSet::new();
    for p in &report.entities[0].promises {
        for f in p.per_place() {
            if let PlaceFinding::Write {
                at, transitions, ..
            } = f
            {
                for t in transitions {
                    let trace = t.trace();
                    let last = trace.last().expect("a step");
                    assert_eq!(
                        last.process,
                        format!("Legacy.run{}", (at.line - 100) / 10),
                        "{}",
                        check::report::render(&report)
                    );
                    seen.insert(at.line);
                }
            }
        }
    }
    assert_eq!(seen, BTreeSet::from([102, 105, 112, 115, 122, 125]));
}

/// The havoc-only processes of a model run as one (`docs/model.md`,
/// "Havoc-only processes"): the model does not grow with their number, and
/// every one of them is still reported where it is, with a trace that ends
/// in it. Seen failing without the collapse: the states and the module grew
/// with every process.
#[test]
fn havoc_only_processes_do_not_grow_the_model() {
    let size = |n: u32| {
        let dir =
            std::env::temp_dir().join(format!("anabasis-havoc-only-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let report = check::check(
            &havoc_only_ir(n),
            &Options {
                checker: Checker::everystate(),
                instances: check::DEFAULT_INSTANCES,
                values: check::DEFAULT_VALUES,
                rows: check::DEFAULT_ROWS,
                symmetry: check::DEFAULT_SYMMETRY,
                budget: check::Budget::HOUR,
                scope: check::Scope::default(),
                entity_scopes: Default::default(),
                out: Some(dir.clone()),
            },
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let module = std::fs::read_to_string(dir.join("Anabasis_Doc.tla")).expect("the module");
        let _ = std::fs::remove_dir_all(&dir);
        (
            report.entities[0].states,
            report.entities[0].processes,
            module.len(),
        )
    };
    let (few, many) = (size(2), size(6));
    assert_eq!((few.0, few.1), (many.0, many.1), "states and processes");
    // Only the list of places grows: one location per process.
    let per_process = (many.2 - few.2) / 4;
    assert!(
        per_process < 40,
        "{per_process} bytes of module per process"
    );

    // Every place is still reported, on both checkers, each with a trace
    // whose last step is that process at that place.
    let report = check(&havoc_only_ir(5));
    let lines: BTreeSet<u32> = offending(&report, Promise::NoStaleTransition)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    assert_eq!(lines, BTreeSet::from([101, 111, 121, 131, 141]));
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Violated);
    for p in &report.entities[0].promises {
        for f in p.per_place() {
            if let PlaceFinding::Write {
                at, transitions, ..
            } = f
            {
                for t in transitions {
                    let trace = t.trace();
                    let last = trace.last().expect("a step");
                    assert_eq!(
                        (last.at.line, last.process.as_str()),
                        (
                            at.line,
                            format!("Legacy.run{}", (at.line - 101) / 10).as_str()
                        ),
                        "{}",
                        check::report::render(&report)
                    );
                }
            }
        }
    }
}

/// `Doc.settle` reads the row, goes through `havocs` calls the extractor
/// cannot follow (`opaque_steps`, from line 41) and closes the row; in a
/// transaction with `in_tx`. Next to a create, an open, and a void in a
/// transaction, which holds the row lock.
fn settle_ir(havocs: u32, in_tx: bool) -> Ir {
    let mut body = vec![read("doc", "id", 31), guard_throw("doc", &["OPEN"], 32)];
    body.extend(opaque_steps(40, havocs));
    body.push(write(by_id("id"), json!("any"), "DONE", 90));
    let body = if in_tx {
        vec![tx("read_committed", 30, body)]
    } else {
        body
    };
    ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.open",
                10,
                vec![write(by_id("id"), json!({"in": ["NEW"]}), "OPEN", 11)],
            ),
            process("Doc.settle", 29, body),
            process(
                "Doc.void",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        read("doc", "id", 22),
                        guard_throw("doc", &["NEW", "OPEN"], 23),
                        write(by_id("id"), json!("any"), "VOID", 25),
                    ],
                )],
            ),
        ],
    )
}

/// The model of `ir`'s entity as `check` builds and runs it: its states,
/// and whether its module has the havoc step.
fn states_and_havoc_step(ir: &Ir, name: &str) -> (u64, bool) {
    let dir = std::env::temp_dir().join(format!("anabasis-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let report = check::check(
        ir,
        &Options {
            checker: Checker::everystate(),
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: Some(dir.clone()),
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    let module = std::fs::read_to_string(dir.join("Anabasis_Doc.tla")).expect("the module");
    let _ = std::fs::remove_dir_all(&dir);
    (report.entities[0].states, module.contains("\nHavoc =="))
}

/// The havocs of a model outside transactions run as one step of the model
/// (`docs/model.md`, "Havoc subsumption"): the states no longer grow with the
/// havocs a run goes through, and each havoc is still reported where it is,
/// with a trace that ends there. Seen failing with a step per havoc:
#[test]
fn havoc_steps_do_not_grow_the_model() {
    let (two, step) = states_and_havoc_step(&settle_ir(2, false), "settle-2");
    let (six, _) = states_and_havoc_step(&settle_ir(6, false), "settle-6");
    assert_eq!(two, six, "states with 2 havocs, and with 6");
    assert!(step, "the module has the havoc step");

    let report = check(&settle_ir(3, false));
    let havocs = BTreeSet::from([42, 45, 48]);
    for promise in [Promise::TerminalIsFinal, Promise::NoStaleTransition] {
        let lines: BTreeSet<u32> = offending(&report, promise)
            .into_iter()
            .map(|(line, _)| line)
            .collect();
        assert!(
            havocs.is_subset(&lines),
            "{promise}: {lines:?}\n{}",
            check::report::render(&report)
        );
    }
    // The close still acts on a row it read OPEN, which may have changed.
    assert!(
        offending(&report, Promise::NoStaleTransition)
            .iter()
            .any(|(line, _)| *line == 90),
        "{}",
        check::report::render(&report)
    );
    for p in &report.entities[0].promises {
        for f in p.per_place() {
            if let PlaceFinding::Write {
                at, transitions, ..
            } = f
                && havocs.contains(&at.line)
            {
                for t in transitions {
                    let trace = t.trace();
                    let last = trace.last().expect("a step");
                    assert_eq!(
                        (last.at.line, last.process.as_str()),
                        (at.line, "Doc.settle"),
                        "{}",
                        check::report::render(&report)
                    );
                }
            }
        }
    }
}

/// A model with a havoc inside a transaction keeps a step per havoc: such
/// a havoc may write through the run's connection, which holds the row lock.
/// Its states still grow with the havocs, and the module has no havoc step.
#[test]
fn a_havoc_in_a_transaction_keeps_a_step_per_havoc() {
    let (two, step) = states_and_havoc_step(&settle_ir(2, true), "settle-tx-2");
    let (four, _) = states_and_havoc_step(&settle_ir(4, true), "settle-tx-4");
    assert!(!step, "no havoc step with a havoc in a transaction");
    assert!(two < four, "{two} states with 2 havocs, {four} with 4");
    let report = check(&settle_ir(2, true));
    let lines: BTreeSet<u32> = offending(&report, Promise::TerminalIsFinal)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    assert!(
        BTreeSet::from([42, 45]).is_subset(&lines),
        "{lines:?}\n{}",
        check::report::render(&report)
    );
}

/// A model with a havoc in a loop keeps a step per havoc: the walk past it
/// may come back to the loop's head, where it stops, which would lose what
/// the rest of the iteration does. Here the close acts on a row read OPEN
/// that a havoc in the loop changed, past a test of that read in the same
/// iteration. Seen failing with such havocs run as one step: no stale write
/// at line 90.
#[test]
fn a_havoc_in_a_loop_keeps_a_step_per_havoc() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.open",
                10,
                vec![write(by_id("id"), json!({"in": ["NEW"]}), "OPEN", 11)],
            ),
            process(
                "Doc.settle",
                29,
                vec![
                    read("doc", "id", 31),
                    json!({"op": "read_many", "entity": "Doc", "where": "any", "bind": "all",
                           "at": at(33)}),
                    json!({"op": "for_each", "source": "all", "bind": "all[]", "at": at(34),
                    "body": [
                        {"op": "havoc", "entity": "Doc", "at": at(35)},
                        guard_throw("doc", &["OPEN"], 36),
                    ]}),
                    write(by_id("id"), json!("any"), "DONE", 90),
                ],
            ),
        ],
    );
    let report = check(&ir);
    assert!(
        offending(&report, Promise::NoStaleTransition)
            .iter()
            .any(|(line, _)| *line == 90),
        "{}",
        check::report::render(&report)
    );
    let (_, step) = states_and_havoc_step(&ir, "loop");
    assert!(!step, "no havoc step with a havoc in a loop");
}

/// The same for a user promise: every havoc-only process breaks it where
/// it is.
#[test]
fn havoc_only_processes_each_break_a_user_promise() {
    let mut processes = vec![process("Acct.open", 1, vec![acct_create(json!(0), 2)])];
    for i in 0..4u32 {
        let line = 100 + 10 * i;
        processes.push(process(
            &format!("Acct.legacy{i}"),
            line,
            vec![json!({"op": "havoc", "entity": "Acct", "at": at(line + 1)})],
        ));
    }
    let (report, s) = user_check(&acct(vec![floor("bal-floor", 0)], processes));
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![101, 111, 121, 131]),
        "{}",
        check::report::render(&report)
    );
    // Only the create is a process of the model: the havoc step stands for
    // the others (`docs/model.md`, "Havoc subsumption").
    assert_eq!(report.promises[0].slice.by_process.len(), 1);
}

/// A lock on a row that does not exist yet locks nothing. With an id made at
/// creation nobody can hold the id before the row exists, so `FOR UPDATE`
/// always finds it; with an id the client chooses, it may not.
#[test]
fn only_a_client_chosen_id_can_name_a_row_before_it_exists() {
    let locked = |generated: &[&str]| {
        let step = |name: &str, line: u32, allowed: &[&str], to: &str| {
            process(
                name,
                line,
                vec![tx(
                    "read_committed",
                    line + 1,
                    vec![
                        json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "id"},
                               "at": at(line + 2)}),
                        read("doc", "id", line + 3),
                        guard_throw("doc", allowed, line + 4),
                        write(by_id("id"), json!("any"), to, line + 6),
                    ],
                )],
            )
        };
        ir(
            generated,
            vec![
                process("Doc.create", 1, vec![create(2)]),
                step("Doc.finish", 10, &["NEW"], "DONE"),
                step("Doc.void", 20, &["NEW"], "VOID"),
            ],
        )
    };
    let made_at_creation = check(&locked(&["id"]));
    assert_eq!(
        made_at_creation.verdict(Promise::NoStaleTransition),
        Verdict::Holds,
        "{}",
        check::report::render(&made_at_creation)
    );
    let chosen = check(&locked(&[]));
    assert_eq!(
        offending(&chosen, Promise::NoStaleTransition),
        vec![(16, "VOID -> DONE".into()), (26, "DONE -> VOID".into())],
        "{}",
        check::report::render(&chosen)
    );
}

/// When nothing in the code creates the entity, rows come from elsewhere,
/// in any status.
#[test]
fn rows_nothing_creates_may_start_in_any_status() {
    let ir = ir(
        &["id"],
        vec![process(
            "Doc.void",
            10,
            vec![write(by_id("id"), json!({"in": ["DONE"]}), "VOID", 11)],
        )],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![(11, "DONE -> VOID".into())]
    );
    assert!(
        report.entities[0].notes[0].contains("may start in any status"),
        "{:?}",
        report.entities[0].notes
    );
}

/// The IR drops filters it does not track, so a write may match no row even
/// when the status matches; the run goes on down the path for no match.
#[test]
fn a_write_may_miss_a_row_whose_status_matches() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create_as("OPEN", 2)]),
            process(
                "Doc.close",
                10,
                vec![
                    json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                           "where": {"in": ["OPEN"]}, "to": "DONE", "on_no_match": "noop",
                           "bind": "closed", "at": at(11)}),
                    json!({"op": "if", "cond": {"not": {"matched": "closed"}}, "at": at(12),
                           "then": [write(by_id("id"), json!({"in": ["OPEN"]}), "VOID", 13)]}),
                ],
            ),
        ],
    );
    let report = check(&ir);
    // VOID is reached only through a first write that missed an OPEN row;
    // NEW is dead because rows are created OPEN.
    assert_eq!(
        offending(&report, Promise::NoDeadState),
        vec![(0, "NEW".into())],
        "{}",
        check::report::render(&report)
    );
}

/// A lock and a tested read guard a write only on the row they name.
#[test]
fn a_lock_guards_only_writes_to_its_row() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.move",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "a"},
                               "at": at(12)}),
                        read("doc", "a", 13),
                        guard_throw("doc", &["OPEN"], 14),
                        write(by_id("a"), json!("any"), "DONE", 16),
                        write(by_id("b"), json!("any"), "DONE", 17),
                    ],
                )],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TransitionIsGuarded),
        vec![(17, String::new())]
    );
}

fn guard_in_throw(bind: &str, banned: &[&str], line: u32) -> Value {
    json!({"op": "if", "cond": {"status": bind, "in": banned}, "at": at(line),
           "then": [{"op": "throw", "at": at(line + 1)}]})
}

/// `if (doc.status === 'VOID') throw` tests the status as much as
/// `if (doc.status !== 'OPEN') throw` does.
#[test]
fn an_equality_test_that_throws_narrows_what_the_run_assumes() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.void",
                10,
                vec![write(by_id("id"), json!({"in": ["NEW"]}), "VOID", 11)],
            ),
            process(
                "Doc.finish",
                20,
                vec![
                    read("doc", "id", 21),
                    guard_in_throw("doc", &["VOID"], 22),
                    write(by_id("id"), json!("any"), "DONE", 24),
                ],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::NoStaleTransition),
        vec![(24, "VOID -> DONE".into())],
        "{}",
        check::report::render(&report)
    );
}

/// Code before a serializable transaction is not part of it: others run in
/// between.
#[test]
fn a_serializable_transaction_starts_at_its_first_statement() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create_as("OPEN", 2)]),
            process(
                "Doc.void",
                10,
                vec![write(by_id("id"), json!({"in": ["OPEN"]}), "VOID", 11)],
            ),
            process(
                "Doc.finish",
                20,
                vec![
                    read("doc", "id", 21),
                    guard_throw("doc", &["OPEN"], 22),
                    tx(
                        "serializable",
                        24,
                        vec![write(by_id("id"), json!("any"), "DONE", 25)],
                    ),
                ],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![(25, "VOID -> DONE".into())],
        "{}",
        check::report::render(&report)
    );
}

/// The transaction that creates a row may hand its id out before it
/// commits: a `FOR UPDATE` in that gap finds no committed row and locks
/// nothing.
#[test]
fn an_id_can_leak_before_the_create_commits() {
    let step = |name: &str, line: u32, to: &str| {
        process(
            name,
            line,
            vec![tx(
                "read_committed",
                line + 1,
                vec![
                    json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "id"},
                           "at": at(line + 2)}),
                    read("doc", "id", line + 3),
                    guard_throw("doc", &["NEW"], line + 4),
                    write(by_id("id"), json!("any"), to, line + 6),
                ],
            )],
        )
    };
    let ir = ir(
        &["id"],
        vec![
            process(
                "Doc.create",
                1,
                vec![tx("read_committed", 2, vec![create(3)])],
            ),
            step("Doc.finish", 10, "DONE"),
            step("Doc.void", 20, "VOID"),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::NoStaleTransition),
        vec![(16, "VOID -> DONE".into()), (26, "DONE -> VOID".into())],
        "{}",
        check::report::render(&report)
    );
}

/// An id made at creation can be learnt in the middle of a run, after the
/// run created the row itself.
#[test]
fn an_id_made_at_creation_is_needed_only_when_it_is_used() {
    let ir = ir(
        &["id"],
        vec![process(
            "Doc.selfMade",
            1,
            vec![tx(
                "read_committed",
                2,
                vec![
                    create_as("VOID", 3),
                    write(by_id("job.docId"), json!("any"), "DONE", 4),
                    json!({"op": "throw", "at": at(5)}),
                ],
            )],
        )],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![(4, "VOID -> DONE".into())],
        "{}",
        check::report::render(&report)
    );
    // The step that is rolled back still says what it wrote.
    let last = report.entities[0]
        .promises
        .iter()
        .find(|p| p.promise == Promise::TerminalIsFinal)
        .and_then(|p| p.per_place().next())
        .and_then(|f| match f {
            PlaceFinding::Write { transitions, .. } => transitions[0].trace().last().cloned(),
            _ => None,
        })
        .expect("a counterexample");
    assert!(
        last.what.contains("VOID -> DONE") && last.what.contains("rolls back"),
        "{}",
        last.what
    );
}

/// A test guards a write only when the write depends on it.
#[test]
fn a_test_the_write_does_not_depend_on_guards_nothing() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.move",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "id"},
                               "at": at(12)}),
                        read("doc", "id", 13),
                        json!({"op": "if", "cond": {"status": "doc", "in": ["OPEN"]}, "at": at(14),
                               "then": [write(by_id("id"), json!("any"), "DONE", 15)]}),
                        write(by_id("id"), json!("any"), "VOID", 17),
                    ],
                )],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TransitionIsGuarded),
        vec![(17, String::new())]
    );
}

/// A serializable transaction that creates the row still lets others run
/// between its last statement and its commit: it may hand the id out first.
#[test]
fn a_serializable_create_can_leak_its_id_before_it_commits() {
    let step = |name: &str, line: u32, to: &str| {
        process(
            name,
            line,
            vec![tx(
                "read_committed",
                line + 1,
                vec![
                    json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "id"},
                           "at": at(line + 2)}),
                    read("doc", "id", line + 3),
                    guard_throw("doc", &["NEW"], line + 4),
                    write(by_id("id"), json!("any"), to, line + 6),
                ],
            )],
        )
    };
    let ir = ir(
        &["id"],
        vec![
            process(
                "Doc.create",
                1,
                vec![tx("serializable", 2, vec![create(3)])],
            ),
            step("Doc.finish", 10, "DONE"),
            step("Doc.void", 20, "VOID"),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::NoStaleTransition),
        vec![(16, "VOID -> DONE".into()), (26, "DONE -> VOID".into())],
        "{}",
        check::report::render(&report)
    );
}

/// One run that commits a transaction per outer iteration, with an inner
/// loop inside each: others can act between two of its commits.
#[test]
fn a_run_can_commit_and_go_on_to_the_next_outer_iteration() {
    let states: Vec<Value> = ["NEW", "OPEN", "HELD", "VOID"]
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"name": s, "at": format!("prisma/schema.prisma:{}:3", i + 2)}))
        .collect();
    let value = json!({
        "ir": 6,
        "entities": [{
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "NEW",
            "terminal": ["VOID"],
            "generated": ["id"],
            "states": states,
        }],
        "processes": [
            process("Doc.create", 1, vec![create(2)]),
            // Starts once per row: every later run misses NEW and throws.
            process("Doc.batch", 10, vec![
                json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                       "where": {"in": ["NEW"]}, "to": "OPEN", "on_no_match": "noop",
                       "bind": "started", "at": at(11)}),
                json!({"op": "if", "cond": {"not": {"matched": "started"}}, "at": at(12),
                       "then": [{"op": "throw", "at": at(13)}]}),
                json!({"op": "for_each", "bind": "g", "at": at(14), "body": [
                    tx("read_committed", 15, vec![
                        json!({"op": "for_each", "bind": "i", "at": at(16), "body": [
                            json!({"op": "if", "cond": "opaque", "at": at(17),
                                   "then": [write(by_id("id"), json!({"in": ["OPEN"]}), "HELD", 18)],
                                   "else": [write(by_id("id"), json!({"in": ["VOID"]}), "OPEN", 19)]}),
                        ]}),
                    ]),
                ]}),
            ]),
            // Can act only on what a committed iteration left.
            process("Doc.void", 30, vec![write(by_id("id"), json!({"in": ["HELD"]}), "VOID", 31)]),
        ],
        "transition_tables": [],
        "uncovered": [],
    });
    let ir: Ir = serde_json::from_value(value).expect("IR");
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![(19, "VOID -> OPEN".into())],
        "{}",
        check::report::render(&report)
    );
}

// User promises (M4): one entity `Acct`, OPEN or SHUT, with an `Int` field
// `bal`. Each test checks one promise on hand-written IR.

/// `Acct` with the promises and processes given.
fn acct(promises: Vec<Value>, processes: Vec<Value>) -> Ir {
    let value = json!({
        "ir": 6,
        "entities": [{
            "name": "Acct",
            "status": {"field": "status", "enum": "AcctStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "OPEN",
            "terminal": ["SHUT"],
            "generated": ["id"],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "SHUT", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [{"name": "bal", "at": "prisma/schema.prisma:21:3"}],
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": promises,
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// `name`: `bal >= floor`.
fn floor(name: &str, floor: i64) -> Value {
    json!({"name": name, "entity": "Acct", "at": "anabasis.promises.ts:1:1",
           "holds": {"cmp": [{"field": "bal"}, ">=", floor]}})
}

fn acct_create(bal: Value, line: u32) -> Value {
    json!({"op": "create", "entity": "Acct", "status": {"default": true}, "set": {"bal": bal},
           "at": at(line)})
}

fn acct_read(bind: &str, line: u32) -> Value {
    json!({"op": "read", "entity": "Acct", "row": {"id": "id"}, "where": "any", "bind": bind,
           "on_no_match": "throw", "at": at(line)})
}

/// A write of `bal` by id, with the status filter and numeric filter given.
fn acct_write(filter: Value, matches: Value, set: Value, line: u32) -> Value {
    json!({"op": "write", "entity": "Acct", "row": {"id": "id"}, "where": filter, "match": matches,
           "set": {"bal": set}, "on_no_match": "noop", "at": at(line)})
}

/// `if (cond) throw`.
fn throw_if(cond: Value, line: u32) -> Value {
    json!({"op": "if", "cond": cond, "at": at(line), "then": [{"op": "throw", "at": at(line + 1)}]})
}

fn cmp(left: Value, op: &str, right: Value) -> Value {
    json!({"cmp": [left, op, right]})
}

/// `name` -> (verdict, lines of its violations), and the state count of
/// each user promise; TLC must agree with everystate on all of it.
fn user_check(ir: &Ir) -> (Report, Vec<(String, Verdict, Vec<u32>)>) {
    let summary = |r: &Report| {
        r.promises
            .iter()
            .map(|p| {
                let lines = p.per_place().map(|f| f.at.line).collect();
                (p.promise.clone(), p.verdict, lines)
            })
            .collect::<Vec<_>>()
    };
    let report = run(ir, Checker::everystate());
    match Checker::tlc() {
        Ok(tlc) => {
            let reference = run(ir, tlc);
            assert_eq!(
                summary(&reference),
                summary(&report),
                "TLC (left) and everystate (right) disagree"
            );
            let states = |r: &Report| r.promises.iter().map(|p| p.states).collect::<Vec<_>>();
            assert_eq!(states(&reference), states(&report), "state counts differ");
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    let s = summary(&report);
    (report, s)
}

fn verdict_of(summary: &[(String, Verdict, Vec<u32>)], name: &str) -> (Verdict, Vec<u32>) {
    let (_, v, lines) = summary
        .iter()
        .find(|(n, ..)| n == name)
        .unwrap_or_else(|| panic!("no report for {name}"));
    (*v, lines.clone())
}

/// A write summary of one tracked field leaves a promise on another field
/// of the same row alone, and breaks the promise on its own field. Seen
/// failing with every summary left out (`held-not-negative` held) and with
/// every summary kept as a havoc (`bal-not-negative` broke at line 21).
#[test]
fn a_write_summary_of_one_field_leaves_the_others_alone() {
    let value = json!({
        "ir": 17,
        "entities": [{
            "name": "Acct",
            "status": {"field": "status", "enum": "AcctStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "OPEN",
            "terminal": ["SHUT"],
            "generated": ["id"],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "SHUT", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [
                {"name": "bal", "at": "prisma/schema.prisma:21:3"},
                {"name": "held", "at": "prisma/schema.prisma:22:3"},
            ],
        }],
        "processes": [
            process("Acct.open", 1, vec![json!({"op": "create", "entity": "Acct",
                "status": {"default": true}, "set": {"bal": 0, "held": 0}, "at": at(2)})]),
            process("Acct.hold", 5, vec![
                acct_read("a", 6),
                throw_if(cmp(json!("a.held"), ">=", json!(1)), 7),
                json!({"op": "write", "entity": "Acct", "row": {"id": "id"}, "where": "any",
                       "match": [{"field": "held", "op": "<", "value": 1}],
                       "set": {"held": {"add": 1}}, "on_no_match": "noop", "at": at(9)}),
            ]),
            process("Acct.notify", 20, vec![
                json!({"op": "havoc", "entity": "Acct", "fields": ["held"], "at": at(21)}),
            ]),
        ],
        "transition_tables": [],
        "promises": [
            {"name": "bal-not-negative", "entity": "Acct", "at": "anabasis.promises.ts:1:1",
             "holds": {"cmp": [{"field": "bal"}, ">=", 0]}},
            {"name": "held-not-negative", "entity": "Acct", "at": "anabasis.promises.ts:2:1",
             "holds": {"cmp": [{"field": "held"}, ">=", 0]}},
        ],
        "uncovered": [],
    });
    let ir: Ir = serde_json::from_value(value).expect("IR");
    let (_, summary) = user_check(&ir);
    assert_eq!(
        verdict_of(&summary, "bal-not-negative"),
        (Verdict::Holds, vec![])
    );
    assert_eq!(
        verdict_of(&summary, "held-not-negative"),
        (Verdict::Violated, vec![21])
    );
}

/// A debit that tests the balance it read and writes in another statement
/// races with a second debit; one whose `where` holds the test does not:
/// Postgres evaluates the filter on the row as the writer finds it.
#[test]
fn a_numeric_filter_is_tested_on_the_row_the_write_finds() {
    let open = process("Acct.open", 1, vec![acct_create(json!(1), 2)]);
    let debit = |guarded: bool| {
        let mut body = vec![throw_if(cmp(json!("amt"), "<=", json!(0)), 11)];
        if guarded {
            body.push(acct_write(
                json!("any"),
                json!([{"field": "bal", "op": ">=", "value": "amt"}]),
                json!({"sub": "amt"}),
                14,
            ));
        } else {
            body.push(acct_read("a", 12));
            body.push(throw_if(cmp(json!("a.bal"), "<", json!("amt")), 13));
            body.push(acct_write(
                json!("any"),
                json!([]),
                json!({"sub": "amt"}),
                15,
            ));
        }
        process("Acct.debit", 10, body)
    };
    let (report, racy) = user_check(&acct(
        vec![floor("bal-floor", 0)],
        vec![open.clone(), debit(false)],
    ));
    assert_eq!(
        verdict_of(&racy, "bal-floor"),
        (Verdict::Violated, vec![15]),
        "{}",
        check::report::render(&report)
    );
    let (report, guarded) = user_check(&acct(vec![floor("bal-floor", 0)], vec![open, debit(true)]));
    assert_eq!(
        verdict_of(&guarded, "bal-floor"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// A transaction that debits first and rolls back when the balance it read
/// was too small never leaves a committed negative balance. The write lands
/// below zero, and stays there while the transaction runs one more
/// statement, but only its own transaction sees it.
#[test]
fn a_user_promise_is_checked_on_the_committed_row() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(1), 2)]),
            process(
                "Acct.debit",
                10,
                vec![
                    throw_if(cmp(json!("amt"), "<=", json!(0)), 11),
                    tx(
                        "read_committed",
                        12,
                        vec![
                            json!({"op": "lock", "kind": "row", "entity": "Acct", "row": {"id": "id"},
                                   "at": at(13)}),
                            acct_read("a", 14),
                            acct_write(json!("any"), json!([]), json!({"sub": "amt"}), 15),
                            acct_read("again", 16),
                            throw_if(
                                json!({"or": [cmp(json!("a.bal"), "<", json!("amt")),
                                              cmp(json!("again.bal"), "<", json!(0))]}),
                                17,
                            ),
                        ],
                    ),
                ],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// An input is one value for the whole run: the amount tested positive is
/// the amount credited.
#[test]
fn an_input_is_one_value_for_the_run() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.credit",
                10,
                vec![
                    throw_if(cmp(json!("body.amt"), "<=", json!(0)), 11),
                    acct_write(json!("any"), json!([]), json!({"add": "body.amt"}), 13),
                ],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// A promise that does not name the status leaves it out of its model, and
/// a status filter with it: the filter only matches more rows.
#[test]
fn a_status_filter_is_dropped_when_the_promise_leaves_the_status_out() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.fee",
                10,
                vec![acct_write(
                    json!({"in": ["OPEN"]}),
                    json!([]),
                    json!({"sub": 1}),
                    11,
                )],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![11]),
        "{}",
        check::report::render(&report)
    );
}

/// A value outside the range is not followed further, but the promise it
/// breaks is checked on the exact value first.
#[test]
fn a_value_past_the_range_still_breaks_the_promise() {
    let ir = acct(
        vec![floor("bal-floor", -50)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.wipe",
                10,
                vec![acct_write(json!("any"), json!([]), json!(-100), 11)],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![11]),
        "{}",
        check::report::render(&report)
    );
    let notes = &report.promises[0].notes;
    assert!(
        notes
            .iter()
            .any(|n| n.contains("left the range") && n.contains(&at(11))),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n.contains("compares with -100, -50, which the range")),
        "{notes:?}"
    );
}

/// A comparison with a field of a read that found no row is false: the run
/// goes on past `if (a?.bal < amt) throw`.
#[test]
fn a_comparison_on_a_read_that_found_no_row_is_false() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(1), 2)]),
            process(
                "Acct.debit",
                10,
                vec![
                    throw_if(cmp(json!("amt"), "<=", json!(0)), 11),
                    tx(
                        "read_committed",
                        12,
                        vec![
                            json!({"op": "lock", "kind": "row", "entity": "Acct", "row": {"id": "id"},
                                   "at": at(13)}),
                            json!({"op": "read", "entity": "Acct", "row": {"id": "id"}, "where": "any",
                                   "bind": "a", "on_no_match": "noop", "at": at(14)}),
                            throw_if(cmp(json!("a.bal"), "<", json!("amt")), 15),
                            acct_write(json!("any"), json!([]), json!({"sub": "amt"}), 17),
                        ],
                    ),
                ],
            ),
        ],
    );
    // The read may miss the row (a filter the IR dropped), so the test is
    // false, and the debit lands on a balance it never compared.
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![17]),
        "{}",
        check::report::render(&report)
    );
}

#[test]
fn havoc_may_break_a_user_promise() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.legacy",
                10,
                vec![json!({"op": "havoc", "entity": "Acct", "at": at(11)})],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![11]),
        "{}",
        check::report::render(&report)
    );
}

/// A promise on the status and the balance together: closing reads a zero
/// balance and writes the status in another statement, while a credit only
/// asks for an OPEN account.
#[test]
fn a_promise_can_join_the_status_and_a_number() {
    let empty_when_shut = json!({"name": "shut-is-empty", "entity": "Acct",
        "at": "anabasis.promises.ts:2:1",
        "holds": {"or": [{"cmp": [{"field": "status"}, "!=", "SHUT"]},
                         {"cmp": [{"field": "bal"}, "=", 0]}]}});
    let ir = acct(
        vec![empty_when_shut],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.credit",
                10,
                vec![
                    throw_if(cmp(json!("amt"), "<=", json!(0)), 11),
                    acct_write(
                        json!({"in": ["OPEN"]}),
                        json!([]),
                        json!({"add": "amt"}),
                        13,
                    ),
                ],
            ),
            process(
                "Acct.shut",
                20,
                vec![
                    acct_read("a", 21),
                    throw_if(json!({"not": cmp(json!("a.bal"), "=", json!(0))}), 22),
                    json!({"op": "write", "entity": "Acct", "row": {"id": "id"},
                           "where": {"in": ["OPEN"]}, "to": "SHUT", "on_no_match": "noop",
                           "at": at(24)}),
                ],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "shut-is-empty"),
        (Verdict::Violated, vec![24]),
        "{}",
        check::report::render(&report)
    );
}

/// A test against a literal past the declared range widens the range to it:
/// otherwise the branch it guards would never be taken.
#[test]
fn the_range_covers_every_literal_the_code_compares_with() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.bulk",
                10,
                vec![
                    throw_if(cmp(json!("amt"), "<", json!(5)), 11),
                    acct_write(json!("any"), json!([]), json!({"sub": "amt"}), 13),
                ],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![13]),
        "{}",
        check::report::render(&report)
    );
}

/// When no row in the range keeps the promise, the model has no state and
/// nothing is checked: an error, never a pass.
#[test]
fn a_promise_no_row_in_the_range_keeps_is_an_error() {
    let never = json!({"name": "never", "entity": "Acct", "at": "anabasis.promises.ts:1:1",
        "holds": {"and": [{"cmp": [{"field": "bal"}, ">=", 2]}, {"cmp": [{"field": "bal"}, "<=", -2]}]}});
    let ir = acct(
        vec![never],
        vec![process(
            "Acct.fee",
            10,
            vec![acct_write(json!("any"), json!([]), json!({"sub": 1}), 11)],
        )],
    );
    let result = check::check(
        &ir,
        &Options {
            checker: Checker::everystate(),
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    );
    let err = match result {
        Ok(report) => panic!("checked:\n{}", check::report::render(&report)),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("nothing could be checked"), "{err}");
}

/// `name`: `bal <= ceiling`.
fn ceiling(name: &str, ceiling: i64) -> Value {
    json!({"name": name, "entity": "Acct", "at": "anabasis.promises.ts:1:1",
           "holds": {"cmp": [{"field": "bal"}, "<=", ceiling]}})
}

/// One refinement as the tests compare it: range before, range after, the
/// lines that asked for it.
type Round = ((i64, i64), (i64, i64), Vec<u32>);

/// The refinements of the report of `name`.
fn refinements(report: &Report, name: &str) -> Vec<Round> {
    report
        .promises
        .iter()
        .find(|p| p.promise == name)
        .unwrap_or_else(|| panic!("no report for {name}"))
        .refinements
        .iter()
        .map(|r| (r.from, r.to, r.at.iter().map(|l| l.line).collect()))
        .collect()
}

/// A debit of 5 from 0 leaves -5 uncommitted, outside the range -2..6: a
/// violation at line 12 that only that value raised. Every refined round
/// still stops somewhere (a debit that misses and a credit that lands grow
/// the balance without end), and a stop could hide what the run does next,
/// so no refined verdict is kept: the unrefined one stands, with a note.
#[test]
fn a_refined_model_that_still_stops_keeps_the_unrefined_verdict() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.batch",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        acct_write(json!("any"), json!([]), json!({"sub": 5}), 12),
                        acct_write(json!("any"), json!([]), json!({"add": 1}), 13),
                    ],
                )],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![12, 13]),
        "{}",
        check::report::render(&report)
    );
    assert_eq!(refinements(&report, "bal-floor"), vec![]);
    let notes = &report.promises[0].notes;
    assert!(
        notes
            .iter()
            .any(|n| n.contains(&at(12)) && n.contains("unrefined verdict")),
        "{notes:?}"
    );
}

/// From the cross-review: from 5, a top-up of 6 leaves 11 uncommitted,
/// outside -2..6, a violation only that value raised. A refined round
/// follows the 11, then stops at -989, which keeps the promise, so it
/// raises no violation; but the run goes on to commit 11. Keeping that
/// round's verdict would be a false pass. A round that stops anywhere is
/// not kept.
#[test]
fn a_refined_round_that_stops_on_a_value_keeping_the_promise_is_not_kept() {
    let ir = acct(
        vec![ceiling("bal-limit", 5)],
        vec![
            process(
                "Acct.open",
                1,
                vec![
                    throw_if(
                        json!({"or": [cmp(json!("body.bal"), "<=", json!(0)),
                                      cmp(json!("body.bal"), ">", json!(5))]}),
                        2,
                    ),
                    acct_create(json!("body.bal"), 4),
                ],
            ),
            process(
                "Acct.reserve",
                10,
                vec![
                    throw_if(cmp(json!("body.amt"), "<=", json!(0)), 11),
                    tx(
                        "read_committed",
                        12,
                        vec![
                            acct_write(json!("any"), json!([]), json!({"add": "body.amt"}), 13),
                            acct_write(json!("any"), json!([]), json!({"sub": 1000}), 14),
                            acct_write(json!("any"), json!([]), json!({"add": 1000}), 15),
                        ],
                    ),
                ],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    let (verdict, lines) = verdict_of(&s, "bal-limit");
    assert_eq!(
        verdict,
        Verdict::Violated,
        "{}",
        check::report::render(&report)
    );
    assert!(lines.contains(&13), "{lines:?}");
    assert_eq!(refinements(&report, "bal-limit"), vec![]);
}

/// Corpus case 42: a top-up adds an input inside a transaction, reads the
/// row back and throws (rolling back) when it is over the limit. From 1, a
/// top-up of 6 makes 7, outside -2..6: before refinement the model stopped
/// there and reported a violation the rollback rules out. The same top-up
/// without a transaction, undone by a second write, commits 7 for everyone
/// to see: refinement never touches that violation, which a committed value
/// raised.
#[test]
fn a_value_past_the_range_is_followed_to_its_rollback() {
    let top_up = |in_tx: bool| {
        let mut body = vec![
            acct_write(json!("any"), json!([]), json!({"add": "body.amt"}), 13),
            acct_read("again", 14),
        ];
        let over = cmp(json!("again.bal"), ">", json!(5));
        if in_tx {
            body.push(throw_if(over, 15));
            vec![
                throw_if(cmp(json!("body.amt"), "<=", json!(0)), 11),
                tx("read_committed", 12, body),
            ]
        } else {
            body.push(json!({"op": "if", "cond": over, "at": at(15), "then": [
                acct_write(json!("any"), json!([]), json!({"sub": "body.amt"}), 16),
            ]}));
            let mut ops = vec![throw_if(cmp(json!("body.amt"), "<=", json!(0)), 11)];
            ops.extend(body);
            ops
        }
    };
    let project = |in_tx: bool| {
        acct(
            vec![ceiling("bal-limit", 5)],
            vec![
                process(
                    "Acct.open",
                    1,
                    vec![
                        throw_if(
                            json!({"or": [cmp(json!("body.bal"), "<=", json!(0)),
                                          cmp(json!("body.bal"), ">", json!(5))]}),
                            2,
                        ),
                        acct_create(json!("body.bal"), 4),
                    ],
                ),
                process("Acct.topUp", 10, top_up(in_tx)),
            ],
        )
    };

    let (report, s) = user_check(&project(true));
    assert_eq!(
        verdict_of(&s, "bal-limit"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
    assert_eq!(
        refinements(&report, "bal-limit"),
        vec![((-2, 6), (-10, 14), vec![13])]
    );

    let (report, s) = user_check(&project(false));
    assert_eq!(
        verdict_of(&s, "bal-limit"),
        (Verdict::Violated, vec![13]),
        "{}",
        check::report::render(&report)
    );
    assert_eq!(refinements(&report, "bal-limit"), vec![]);
}

/// Refinement stops after `MAX_REFINEMENTS` rounds: a debit of 1000 leaves
/// every range the refinements reach, and the unrefined verdict is
/// reported, with a note that says why.
#[test]
fn refinement_stops_at_its_limit() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.batch",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        acct_write(json!("any"), json!([]), json!({"sub": 1000}), 12),
                        acct_write(json!("any"), json!([]), json!({"add": 1000}), 13),
                    ],
                )],
            ),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![12]),
        "{}",
        check::report::render(&report)
    );
    assert_eq!(refinements(&report, "bal-floor"), vec![]);
    let notes = &report.promises[0].notes;
    assert!(
        notes.iter().any(|n| n.contains(&at(12))
            && n.contains(&format!("tried {} round(s)", check::MAX_REFINEMENTS))),
        "{notes:?}"
    );
}

/// A declared range wider than the usual limit still widens to a literal at
/// its edge: `amt > 50` needs 51 in `[0, 50]`.
#[test]
fn a_literal_at_the_edge_of_a_wide_declared_range_is_covered() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(0), 2)]),
            process(
                "Acct.fee",
                10,
                vec![
                    json!({"op": "if", "cond": cmp(json!("amt"), ">", json!(50)), "at": at(11),
                            "then": [acct_write(json!("any"), json!([]), json!({"sub": 1}), 12)]}),
                ],
            ),
        ],
    );
    let report = check::check(
        &ir,
        &Options {
            checker: Checker::everystate(),
            instances: check::DEFAULT_INSTANCES,
            values: (0, 50),
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(
        report.promises[0].verdict,
        Verdict::Violated,
        "{}",
        check::report::render(&report)
    );
}

// Trace conformance (M5): the module `conform` runs is the model above with
// a record of what each step observed and an initial row in any state. Each
// test feeds `conform` a hand-written trace on hand-written IR, and asserts
// whether the trace is a behaviour of the model.

/// Where the hand-written traces say the project is.
const TRACE_ROOT: &str = "/conform-root";

/// A query of the trace, made at `line` of `src/doc.ts` by run `run`.
fn traced(run: u64, line: u32, model: &str, op: &str, args: Value, result: Value) -> String {
    json!({"anabasis": 1, "ev": "query", "run": run, "tx": null, "model": model, "op": op,
           "args": args, "result": result,
           "site": [format!("{TRACE_ROOT}/src/doc.ts:{line}:20")]})
    .to_string()
}

fn conform_lines(ir: &Ir, lines: &[String]) -> anabasis::conform::Report {
    let events = anabasis::conform::trace::parse(&lines.join("\n")).expect("a trace");
    anabasis::conform::conform(
        ir,
        std::path::Path::new(TRACE_ROOT),
        &events,
        &anabasis::conform::Options {
            database: &anabasis::adapter::postgres::POSTGRES,
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

fn doc(id: &str, status: &str) -> Value {
    json!({"id": id, "status": status})
}

/// `Doc.make` creates a NEW doc; `Doc.open` reads it and writes NEW -> OPEN.
fn make_and_open() -> Ir {
    ir(
        &["id"],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.open",
                10,
                vec![
                    read("d", "id", 11),
                    write(by_id("id"), json!({"in": ["NEW"]}), "OPEN", 12),
                ],
            ),
        ],
    )
}

/// The status a step left is observed: a write that the code says left
/// another status than the model's is not a behaviour of it.
#[test]
fn conform_observes_the_status_a_write_left() {
    let ir = make_and_open();
    let run = |left: &str| {
        conform_lines(
            &ir,
            &[
                traced(1, 2, "Doc", "create", json!({"data": {}}), doc("d1", "NEW")),
                traced(
                    2,
                    11,
                    "Doc",
                    "findUniqueOrThrow",
                    json!({"where": {"id": "d1"}}),
                    doc("d1", "NEW"),
                ),
                traced(
                    2,
                    12,
                    "Doc",
                    "update",
                    json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                    doc("d1", left),
                ),
            ],
        )
    };
    let ok = run("OPEN");
    assert!(ok.conforms(), "{}", anabasis::conform::render(&ok));
    let report = run("DONE");
    let leaves = report.rows[0].leaves.as_ref().expect("the write left DONE");
    assert_eq!((leaves.step, leaves.at.as_str()), (3, "src/doc.ts:12:1"));
}

/// What a read saw is observed: a read that saw another status than the
/// row has in the model is not a behaviour of it.
#[test]
fn conform_observes_the_status_a_read_saw() {
    let ir = make_and_open();
    let report = conform_lines(
        &ir,
        &[
            traced(1, 2, "Doc", "create", json!({"data": {}}), doc("d1", "NEW")),
            traced(
                2,
                11,
                "Doc",
                "findUniqueOrThrow",
                json!({"where": {"id": "d1"}}),
                doc("d1", "VOID"),
            ),
        ],
    );
    let leaves = report.rows[0].leaves.as_ref().expect("the read saw VOID");
    assert_eq!(leaves.step, 2);
    assert!(
        leaves
            .allowed
            .iter()
            .any(|a| a.ends_with("hit, status NEW")),
        "{:?}",
        leaves.allowed
    );
}

/// A trace may start from a row the test made outside the code: the row
/// starts in any state, here OPEN, which no create makes.
#[test]
fn conform_lets_the_row_start_in_any_state() {
    let ir = make_and_open();
    let report = conform_lines(
        &ir,
        &[traced(
            1,
            11,
            "Doc",
            "findUniqueOrThrow",
            json!({"where": {"id": "d9"}}),
            doc("d9", "OPEN"),
        )],
    );
    assert!(report.conforms(), "{}", anabasis::conform::render(&report));
    assert_eq!(report.rows[0].steps, 1);
}

/// The tracked values a write left are observed: `fee` takes 1 from the
/// balance, so a trace where it took 2 leaves the model.
#[test]
fn conform_observes_the_values_a_write_left() {
    let ir = acct(
        vec![floor("bal-floor", 0)],
        vec![
            process("Acct.open", 1, vec![acct_create(json!(2), 2)]),
            process(
                "Acct.fee",
                10,
                vec![acct_write(json!("any"), json!([]), json!({"sub": 1}), 12)],
            ),
        ],
    );
    let acct_row = |bal: i64| json!({"id": "a1", "status": "OPEN", "bal": bal});
    let run = |after: i64| {
        conform_lines(
            &ir,
            &[
                traced(1, 2, "Acct", "create", json!({"data": {}}), acct_row(2)),
                traced(
                    2,
                    12,
                    "Acct",
                    "update",
                    json!({"where": {"id": "a1"}, "data": {"bal": {"decrement": 1}}}),
                    acct_row(after),
                ),
            ],
        )
    };
    let ok = run(1);
    assert!(ok.conforms(), "{}", anabasis::conform::render(&ok));
    let report = run(0);
    let row = report
        .rows
        .iter()
        .find(|r| r.model == "Acct: bal-floor")
        .expect("the promise's model");
    let leaves = row.leaves.as_ref().expect("the fee took 2");
    assert!(leaves.code.ends_with("bal 0"), "{}", leaves.code);
}

/// A query inside the transaction `tx` of run `run`, opened at `tx_line`.
fn traced_tx(
    run: u64,
    tx: u64,
    tx_line: u32,
    line: u32,
    op: &str,
    args: Value,
    result: Value,
) -> String {
    json!({"anabasis": 1, "ev": "query", "run": run, "tx": tx, "model": "Doc", "op": op,
           "args": args, "result": result,
           "site": [format!("{TRACE_ROOT}/src/doc.ts:{line}:20")],
           "txSite": [format!("{TRACE_ROOT}/src/doc.ts:{tx_line}:20")]})
    .to_string()
}

fn commit(run: u64, tx: u64) -> String {
    json!({"anabasis": 1, "ev": "commit", "run": run, "tx": tx}).to_string()
}

fn rollback(run: u64, tx: u64, error: Option<Value>) -> String {
    json!({"anabasis": 1, "ev": "rollback", "run": run, "tx": tx, "error": error}).to_string()
}

/// A nested write files a `havoc` of the other model at the write's own
/// place; the write is still a step of its own entity's model.
#[test]
fn conform_keeps_a_write_that_also_writes_through_a_relation() {
    let ir = ir(
        &["id"],
        vec![process(
            "Doc.settle",
            10,
            vec![
                json!({"op": "havoc", "entity": "Note", "at": at(12)}),
                write(by_id("id"), json!("any"), "OPEN", 12),
            ],
        )],
    );
    let report = conform_lines(
        &ir,
        &[traced(
            1,
            12,
            "Doc",
            "update",
            json!({"where": {"id": "d1"}, "data": {"status": "DONE", "note": {"update": {"x": 1}}}}),
            doc("d1", "DONE"),
        )],
    );
    let leaves = report.rows[0]
        .leaves
        .as_ref()
        .expect("the write left DONE, the IR says OPEN");
    assert!(leaves.code.ends_with("hit, status DONE"), "{}", leaves.code);
}

/// A row only `updateMany` by id touched returns a count, never the row: it
/// is still checked. Two runs cannot both move it from NEW to OPEN.
#[test]
fn conform_checks_a_row_only_an_update_many_named() {
    let ir = ir(
        &[],
        vec![process(
            "Doc.hook",
            10,
            vec![write(by_id("id"), json!({"in": ["NEW"]}), "OPEN", 12)],
        )],
    );
    let hook = |run| {
        traced(
            run,
            12,
            "Doc",
            "updateMany",
            json!({"where": {"id": "d2", "status": "NEW"}, "data": {"status": "OPEN"}}),
            json!({"count": 1}),
        )
    };
    let report = conform_lines(&ir, &[hook(1), hook(2)]);
    assert_eq!(
        report.rows.len(),
        1,
        "{}",
        anabasis::conform::render(&report)
    );
    let leaves = report.rows[0]
        .leaves
        .as_ref()
        .expect("the second hook must miss");
    assert_eq!(leaves.step, 2);
}

/// The model pauses at the commit of a transaction whose code may create
/// the row on every path through it, the create run or not.
#[test]
fn conform_takes_the_commit_pause_of_a_transaction_that_may_create() {
    let ir = ir(
        &[],
        vec![process(
            "Doc.ensure",
            10,
            vec![tx(
                "read_committed",
                11,
                vec![
                    read("d", "id", 12),
                    json!({"op": "if", "cond": {"status": "d", "not_in": ["NEW"]}, "at": at(13),
                           "then": [create(14)]}),
                ],
            )],
        )],
    );
    let mut lines = Vec::new();
    for run in 1..=3 {
        lines.push(traced_tx(
            run,
            run,
            11,
            12,
            "findUniqueOrThrow",
            json!({"where": {"id": "d1"}}),
            doc("d1", "NEW"),
        ));
        lines.push(commit(run, run));
    }
    let report = conform_lines(&ir, &lines);
    assert!(report.conforms(), "{}", anabasis::conform::render(&report));
    assert_eq!(report.rows[0].steps, 6);
}

/// A read with no unique filter (`findFirst` by status) is a step of the
/// row it returned, and the write through its id follows it.
#[test]
fn conform_follows_a_read_with_no_unique_filter() {
    let ir = ir(
        &["id"],
        vec![process(
            "Doc.sweep",
            10,
            vec![
                json!({"op": "read", "entity": "Doc", "row": "*", "where": {"in": ["NEW"]}, "bind": "d",
                       "on_no_match": "noop", "at": at(11)}),
                json!({"op": "if", "cond": {"matched": "d"}, "at": at(12),
                       "then": [write(by_id("d.id"), json!("any"), "OPEN", 13)]}),
            ],
        )],
    );
    let report = conform_lines(
        &ir,
        &[
            traced(
                1,
                11,
                "Doc",
                "findFirst",
                json!({"where": {"status": "NEW"}}),
                doc("d1", "NEW"),
            ),
            traced(
                1,
                13,
                "Doc",
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                doc("d1", "OPEN"),
            ),
        ],
    );
    assert!(report.conforms(), "{}", anabasis::conform::render(&report));
    assert_eq!(report.rows[0].steps, 2);
}

/// A statement that changed a tracked field, for which the model has no
/// step, is outside: here the IR's write sets nothing the model tracks, but
/// the code set the status.
#[test]
fn conform_reports_a_change_the_model_has_no_step_for() {
    let ir = ir(
        &[],
        vec![process(
            "Doc.touch",
            10,
            vec![
                json!({"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                        "on_no_match": "noop", "at": at(12)}),
            ],
        )],
    );
    let report = conform_lines(
        &ir,
        &[traced(
            1,
            12,
            "Doc",
            "update",
            json!({"where": {"id": "d1"}, "data": {"status": "DONE"}}),
            doc("d1", "DONE"),
        )],
    );
    assert!(!report.conforms());
    assert!(
        report
            .outside
            .iter()
            .any(|o| o.why.contains("has no step for it")),
        "{}",
        anabasis::conform::render(&report)
    );
}

/// A statement that names a row by a field the trace never showed for it
/// cannot be placed: the verdict is inconclusive, not a pass.
#[test]
fn conform_is_inconclusive_when_a_statement_cannot_be_placed() {
    let ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
        ],
    );
    let report = conform_lines(
        &ir,
        &[
            traced(1, 2, "Doc", "create", json!({"data": {}}), doc("d1", "NEW")),
            traced(
                2,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-9"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(!report.conforms(), "{}", anabasis::conform::render(&report));
    assert_eq!(report.rows[0].untold.len(), 1);
}

/// A query whose statements in the IR are all of another entity (here only
/// a `havoc` of `Note`) and that changed the status: outside, not dropped.
#[test]
fn conform_reports_a_write_filed_under_another_entity() {
    let ir = ir(
        &[],
        vec![process(
            "Doc.settle",
            10,
            vec![json!({"op": "havoc", "entity": "Note", "at": at(12)})],
        )],
    );
    let report = conform_lines(
        &ir,
        &[traced(
            1,
            12,
            "Doc",
            "update",
            json!({"where": {"id": "d1"}, "data": {"status": "DONE"}}),
            doc("d1", "DONE"),
        )],
    );
    assert!(!report.conforms(), "{}", anabasis::conform::render(&report));
    assert!(
        report
            .outside
            .iter()
            .any(|o| o.why.contains("has no step for it"))
    );
}

/// A statement that changed a row named by a field no row the trace showed
/// has (a row made by another client) is outside, though other rows exist.
#[test]
fn conform_reports_a_change_to_a_row_the_trace_never_identified() {
    let ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
        ],
    );
    let report = conform_lines(
        &ir,
        &[
            traced(
                1,
                2,
                "Doc",
                "create",
                json!({"data": {}}),
                json!({"id": "d1", "status": "NEW", "code": "c-1"}),
            ),
            traced(
                2,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-9"}, "data": {"status": "DONE"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(!report.conforms(), "{}", anabasis::conform::render(&report));
    assert!(
        report
            .outside
            .iter()
            .any(|o| o.why.contains("never identified"))
    );
}

/// A write by id that returns neither the row's id nor a count still says
/// what it set: the row's `code` is `c-2` from then on, so the close by
/// `c-2` is on it, and it left DONE where the model writes VOID.
#[test]
fn conform_follows_a_unique_field_a_write_changed() {
    let ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
        ],
    );
    let report = conform_lines(
        &ir,
        &[
            traced(
                1,
                2,
                "Doc",
                "create",
                json!({"data": {}}),
                json!({"id": "d1", "status": "NEW", "code": "c-1"}),
            ),
            // A rename the IR has no statement for (it touches no status).
            traced(
                3,
                40,
                "Doc",
                "update",
                json!({"where": {"id": "d1"}, "data": {"code": "c-2"}, "select": {"status": true}}),
                json!({"status": "NEW"}),
            ),
            traced(
                2,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "DONE"}}),
                json!({"count": 1}),
            ),
        ],
    );
    let leaves = report.rows[0].leaves.as_ref().expect("the close left DONE");
    assert!(leaves.code.ends_with("hit, status DONE"), "{}", leaves.code);
}

/// Raw SQL the IR has no statement for: a `SELECT` that calls a function
/// may write and is outside; a `SELECT ... FOR UPDATE` only locks.
#[test]
fn conform_reads_raw_sql_it_cannot_match() {
    let ir = make_and_open();
    let raw = |sql: &str| {
        json!({"anabasis": 1, "ev": "query", "run": 1, "tx": null, "model": null, "op": "$queryRaw",
               "args": {"strings": [sql, ")"], "values": ["d1"]}, "result": [],
               "site": [format!("{TRACE_ROOT}/src/doc.ts:40:20")]})
        .to_string()
    };
    let calls = conform_lines(&ir, &[raw("SELECT close_doc(")]);
    assert!(!calls.conforms(), "{}", anabasis::conform::render(&calls));
    let locks = conform_lines(&ir, &[raw(r#"SELECT id FROM "Doc" WHERE id = ("#)]);
    assert!(locks.conforms(), "{}", anabasis::conform::render(&locks));
    let locks = conform_lines(
        &ir,
        &[raw(
            r#"SELECT id FROM "Doc" FOR NO KEY UPDATE SKIP LOCKED LIMIT ("#,
        )],
    );
    assert!(locks.conforms(), "{}", anabasis::conform::render(&locks));
    assert_eq!(locks.ignored.len(), 1);
}

/// After an error reached the database, Postgres aborts the transaction and
/// its `COMMIT` rolls back: its writes leave the trace even though the
/// recorder saw the commit resolve.
#[test]
fn conform_leaves_out_a_transaction_an_error_aborted() {
    let ir = ir(
        &[],
        vec![process(
            "Doc.open",
            10,
            vec![tx(
                "read_committed",
                11,
                vec![write(by_id("id"), json!("any"), "OPEN", 12), create(13)],
            )],
        )],
    );
    let mut failed = serde_json::from_str::<Value>(&traced_tx(
        1,
        1,
        11,
        13,
        "create",
        json!({"data": {}}),
        Value::Null,
    ))
    .expect("JSON");
    failed["error"] =
        json!({"name": "PrismaClientKnownRequestError", "code": "P2002", "message": "unique"});
    // The write left VOID, which the model cannot do: left out, it passes.
    let report = conform_lines(
        &ir,
        &[
            traced_tx(
                1,
                1,
                11,
                12,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                doc("d1", "VOID"),
            ),
            failed.to_string(),
            commit(1, 1),
        ],
    );
    assert_eq!(
        report.failed.len(),
        2,
        "{}",
        anabasis::conform::render(&report)
    );
    assert!(report.conforms(), "{}", anabasis::conform::render(&report));
}

/// A query of a transaction rolled back by an unmodeled failure (forced crash
/// `57P01`, or a failed query with a Prisma code) still has a known call site:
/// if it matches no statement of the IR (or no step of a slice's model) and
/// changes something tracked, it is outside the IR while staying out of steps.
#[test]
fn conform_reports_unmapped_queries_of_rolled_back_transactions() {
    let base = ir(
        &[],
        vec![process(
            "Doc.open",
            10,
            vec![tx(
                "read_committed",
                11,
                vec![write(by_id("id"), json!("any"), "OPEN", 12), create(13)],
            )],
        )],
    );
    let crash = Some(json!({
        "name": "Crash",
        "code": "57P01",
        "message": "the run died here",
    }));

    // 1. Forced crash (`57P01`): an unmapped status write at line 40 inside the
    // rolled-back tx must be reported as outside, while the mapped write at
    // line 12 (which left VOID, forbidden by the model) stays out of steps.
    let crashed = conform_lines(
        &base,
        &[
            traced_tx(
                1,
                1,
                11,
                12,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                doc("d1", "VOID"),
            ),
            traced_tx(
                1,
                1,
                11,
                40,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "DONE"}}),
                doc("d1", "DONE"),
            ),
            rollback(1, 1, crash.clone()),
        ],
    );
    assert!(
        !crashed.conforms(),
        "{}",
        anabasis::conform::render(&crashed)
    );
    assert_eq!(
        crashed.failed,
        ["trace line 1", "trace line 2"],
        "{}",
        anabasis::conform::render(&crashed)
    );
    assert_eq!(
        crashed.outside.len(),
        1,
        "{}",
        anabasis::conform::render(&crashed)
    );
    assert_eq!(crashed.outside[0].line, 2);
    assert_eq!(crashed.outside[0].at.as_deref(), Some("src/doc.ts:40:20"));
    assert!(
        crashed.outside[0]
            .why
            .contains("matches no statement of the IR"),
        "{}",
        crashed.outside[0].why
    );
    assert!(
        crashed.rows.is_empty(),
        "{}",
        anabasis::conform::render(&crashed)
    );
    assert!(
        crashed.unchecked.is_empty(),
        "{}",
        anabasis::conform::render(&crashed)
    );

    // 1b. With a committed row present, the rolled-back mapped write (VOID,
    // which the model forbids) stays out of `d1`'s projected steps while the
    // unmapped write at line 40 is still reported as outside.
    let with_row = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.open",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![write(by_id("id"), json!("any"), "OPEN", 12), create(13)],
                )],
            ),
        ],
    );
    let crashed_with_row = conform_lines(
        &with_row,
        &[
            traced(1, 2, "Doc", "create", json!({"data": {}}), doc("d1", "NEW")),
            traced_tx(
                2,
                1,
                11,
                12,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                doc("d1", "VOID"),
            ),
            traced_tx(
                2,
                1,
                11,
                40,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "DONE"}}),
                doc("d1", "DONE"),
            ),
            rollback(2, 1, crash.clone()),
        ],
    );
    assert!(
        !crashed_with_row.conforms(),
        "{}",
        anabasis::conform::render(&crashed_with_row)
    );
    assert_eq!(crashed_with_row.rows.len(), 1);
    assert_eq!(crashed_with_row.rows[0].steps, 1);
    assert!(crashed_with_row.rows[0].leaves.is_none());
    assert_eq!(crashed_with_row.outside.len(), 1);
    assert_eq!(
        crashed_with_row.outside[0].at.as_deref(),
        Some("src/doc.ts:40:20")
    );

    // 2. Prisma failure (`P2002`) aborting a tx whose `COMMIT` resolved:
    // an earlier unmapped write at line 40 is still outside the IR.
    let mut failed_mapped = serde_json::from_str::<Value>(&traced_tx(
        1,
        1,
        11,
        13,
        "create",
        json!({"data": {}}),
        Value::Null,
    ))
    .expect("JSON");
    failed_mapped["error"] =
        json!({"name": "PrismaClientKnownRequestError", "code": "P2002", "message": "unique"});
    let aborted = conform_lines(
        &base,
        &[
            traced_tx(
                1,
                1,
                11,
                40,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "DONE"}}),
                doc("d1", "DONE"),
            ),
            failed_mapped.to_string(),
            commit(1, 1),
        ],
    );
    assert!(
        !aborted.conforms(),
        "{}",
        anabasis::conform::render(&aborted)
    );
    assert_eq!(
        aborted.outside.len(),
        1,
        "{}",
        anabasis::conform::render(&aborted)
    );
    assert_eq!(aborted.outside[0].at.as_deref(), Some("src/doc.ts:40:20"));
    assert_eq!(aborted.failed, ["trace line 1", "trace line 2"]);

    // 3. The failing query itself is unmapped (`create` at line 41): still outside.
    let mut failed_unmapped = serde_json::from_str::<Value>(&traced_tx(
        1,
        1,
        11,
        41,
        "create",
        json!({"data": {}}),
        Value::Null,
    ))
    .expect("JSON");
    failed_unmapped["error"] =
        json!({"name": "PrismaClientKnownRequestError", "code": "P2002", "message": "unique"});
    let failing_unmapped = conform_lines(
        &base,
        &[
            traced_tx(
                1,
                1,
                11,
                12,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                doc("d1", "VOID"),
            ),
            failed_unmapped.to_string(),
            rollback(
                1,
                1,
                Some(
                    json!({"name": "PrismaClientKnownRequestError", "code": "P2002", "message": "unique"}),
                ),
            ),
        ],
    );
    assert!(
        !failing_unmapped.conforms(),
        "{}",
        anabasis::conform::render(&failing_unmapped)
    );
    assert_eq!(failing_unmapped.outside.len(), 1);
    assert_eq!(
        failing_unmapped.outside[0].at.as_deref(),
        Some("src/doc.ts:41:20")
    );

    // 4. An unmapped read or untracked-field write inside a crashed tx stays ignored.
    let ignored_only = conform_lines(
        &base,
        &[
            traced_tx(
                1,
                1,
                11,
                12,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                doc("d1", "VOID"),
            ),
            traced_tx(
                1,
                1,
                11,
                42,
                "findUnique",
                json!({"where": {"id": "d1"}}),
                doc("d1", "VOID"),
            ),
            traced_tx(
                1,
                1,
                11,
                43,
                "update",
                json!({"where": {"id": "d1"}, "data": {"note": "x"}}),
                doc("d1", "VOID"),
            ),
            rollback(1, 1, crash.clone()),
        ],
    );
    assert!(
        ignored_only.conforms(),
        "{}",
        anabasis::conform::render(&ignored_only)
    );
    assert_eq!(ignored_only.failed.len(), 3);
    assert_eq!(ignored_only.ignored.len(), 2);

    // 5. A mapped write inside a crashed tx that changed `status` when the IR
    // statement sets nothing tracked has no step in the model -> still outside.
    let touch_ir = ir(
        &[],
        vec![process(
            "Doc.touch",
            10,
            vec![tx(
                "read_committed",
                11,
                vec![
                    json!({"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                            "on_no_match": "noop", "at": at(12)}),
                ],
            )],
        )],
    );
    let no_step = conform_lines(
        &touch_ir,
        &[
            traced_tx(
                1,
                1,
                11,
                12,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "DONE"}}),
                doc("d1", "DONE"),
            ),
            rollback(1, 1, crash),
        ],
    );
    assert!(
        !no_step.conforms(),
        "{}",
        anabasis::conform::render(&no_step)
    );
    assert!(
        no_step
            .outside
            .iter()
            .any(|o| o.why.contains("has no step for it")),
        "{}",
        anabasis::conform::render(&no_step)
    );
}

/// `Tracked::new` must not record unique lookup field values from failed or
/// rolled-back transactions: a rolled-back write to `code` never committed, so
/// a later lookup by the rolled-back value must not match the row, while a
/// lookup by the last committed value still matches it.
#[test]
fn conform_does_not_track_unique_fields_from_rolled_back_transactions() {
    let base = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
            process(
                "Doc.rename",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![write(by_id("id"), json!("any"), "OPEN", 22), create(23)],
                )],
            ),
        ],
    );
    let create_d1 = traced(
        1,
        2,
        "Doc",
        "create",
        json!({"data": {}}),
        json!({"id": "d1", "status": "NEW", "code": "c-1"}),
    );
    let crash = Some(json!({
        "name": "Crash",
        "code": "57P01",
        "message": "the run died here",
    }));
    let rolled_back_rename = traced_tx(
        2,
        1,
        21,
        22,
        "update",
        json!({"where": {"id": "d1"}, "data": {"status": "OPEN", "code": "c-2"}}),
        json!({"id": "d1", "status": "OPEN", "code": "c-2"}),
    );

    // 1. After a `57P01` crash rolls back `code = "c-2"`, a later `updateMany`
    // by `code = "c-2"` must NOT match `d1` (would be a false pass if tracked).
    let stale_lookup = conform_lines(
        &base,
        &[
            create_d1.clone(),
            rolled_back_rename.clone(),
            rollback(2, 1, crash.clone()),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        !stale_lookup.conforms(),
        "{}",
        anabasis::conform::render(&stale_lookup)
    );
    assert!(
        stale_lookup
            .outside
            .iter()
            .any(|o| o.why.contains("never identified")),
        "{}",
        anabasis::conform::render(&stale_lookup)
    );

    // 2. After the same crash, a lookup by the committed `code = "c-1"` still
    // matches `d1` and conforms.
    let committed_lookup = conform_lines(
        &base,
        &[
            create_d1.clone(),
            rolled_back_rename.clone(),
            rollback(2, 1, crash.clone()),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        committed_lookup.conforms(),
        "{}",
        anabasis::conform::render(&committed_lookup)
    );
    assert_eq!(committed_lookup.rows.len(), 1);
    assert_eq!(committed_lookup.rows[0].steps, 2);

    // 3. Same when a `P2002` error aborts a transaction whose `COMMIT` resolved:
    // `code = "c-2"` never committed.
    let mut p2002 = serde_json::from_str::<Value>(&traced_tx(
        2,
        1,
        21,
        23,
        "create",
        json!({"data": {}}),
        Value::Null,
    ))
    .expect("JSON");
    p2002["error"] =
        json!({"name": "PrismaClientKnownRequestError", "code": "P2002", "message": "unique"});
    let aborted_stale = conform_lines(
        &base,
        &[
            create_d1.clone(),
            rolled_back_rename.clone(),
            p2002.to_string(),
            commit(2, 1),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        !aborted_stale.conforms(),
        "{}",
        anabasis::conform::render(&aborted_stale)
    );
    assert!(
        aborted_stale
            .outside
            .iter()
            .any(|o| o.why.contains("never identified")),
        "{}",
        anabasis::conform::render(&aborted_stale)
    );

    // 4. A phantom row created only in a rolled-back transaction must not make
    // a later lookup of a committed row by `code` inconclusive (`untold`).
    let phantom = conform_lines(
        &base,
        &[
            traced_tx(
                2,
                1,
                21,
                23,
                "create",
                json!({"data": {}}),
                json!({"id": "d-ghost", "status": "NEW", "code": "c-ghost"}),
            ),
            rollback(2, 1, crash),
            create_d1.clone(),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        phantom.conforms(),
        "{}",
        anabasis::conform::render(&phantom)
    );
    assert_eq!(phantom.rows.len(), 1);
    assert_eq!(phantom.rows[0].row, "d1");

    // 5. Modeled rollback (code threw `ConflictException` after writing `code`):
    // `code = "c-2"` never committed, so a later autocommit lookup by `c-2`
    // must not match `d1`, while `c-1` still matches.
    let modeled_ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
            process(
                "Doc.rename_and_abort",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        write(by_id("id"), json!("any"), "OPEN", 22),
                        json!({"op": "throw", "at": at(24)}),
                    ],
                )],
            ),
        ],
    );
    let app_err = Some(json!({
        "name": "ConflictException",
        "code": null,
        "message": "abort",
    }));
    let modeled_stale = conform_lines(
        &modeled_ir,
        &[
            create_d1.clone(),
            rolled_back_rename.clone(),
            rollback(2, 1, app_err.clone()),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        !modeled_stale.conforms(),
        "{}",
        anabasis::conform::render(&modeled_stale)
    );
    assert!(
        modeled_stale
            .outside
            .iter()
            .any(|o| o.why.contains("never identified")),
        "{}",
        anabasis::conform::render(&modeled_stale)
    );
    let modeled_ok = conform_lines(
        &modeled_ir,
        &[
            create_d1.clone(),
            rolled_back_rename.clone(),
            rollback(2, 1, app_err),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        modeled_ok.conforms(),
        "{}",
        anabasis::conform::render(&modeled_ok)
    );

    // 6. Independent nested transactions: inner `tx 2` fails with `P2002` and
    // rolls back `code = "c-inner"`, while outer `tx 1` commits `code = "c-outer"`.
    // Outer `c-outer` is tracked; inner `c-inner` is not.
    let nested_ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
            process(
                "Doc.outer",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        write(by_id("id"), json!("any"), "OPEN", 22),
                        json!({"op": "if", "cond": "opaque", "at": at(24), "then": [
                            tx(
                                "read_committed",
                                25,
                                vec![
                                    write(by_id("id"), json!("any"), "DONE", 26),
                                    create(27),
                                ],
                            )
                        ]}),
                    ],
                )],
            ),
        ],
    );
    let mut inner_p2002 = serde_json::from_str::<Value>(&traced_tx(
        2,
        2,
        25,
        27,
        "create",
        json!({"data": {}}),
        Value::Null,
    ))
    .expect("JSON");
    inner_p2002["error"] =
        json!({"name": "PrismaClientKnownRequestError", "code": "P2002", "message": "unique"});
    let nested_ok = conform_lines(
        &nested_ir,
        &[
            create_d1.clone(),
            traced_tx(
                2,
                1,
                21,
                22,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN", "code": "c-outer"}}),
                json!({"id": "d1", "status": "OPEN", "code": "c-outer"}),
            ),
            traced_tx(
                2,
                2,
                25,
                26,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "DONE", "code": "c-inner"}}),
                json!({"id": "d1", "status": "DONE", "code": "c-inner"}),
            ),
            inner_p2002.to_string(),
            rollback(
                2,
                2,
                Some(
                    json!({"name": "PrismaClientKnownRequestError", "code": "P2002", "message": "unique"}),
                ),
            ),
            commit(2, 1),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-outer"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        nested_ok.conforms(),
        "{}",
        anabasis::conform::render(&nested_ok)
    );
    assert_eq!(nested_ok.failed, ["trace line 3", "trace line 4"]);
    // And looking up the rolled-back inner value `c-inner` must NOT match `d1`.
    let nested_stale = conform_lines(
        &nested_ir,
        &[
            create_d1.clone(),
            traced_tx(
                2,
                1,
                21,
                22,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN", "code": "c-outer"}}),
                json!({"id": "d1", "status": "OPEN", "code": "c-outer"}),
            ),
            traced_tx(
                2,
                2,
                25,
                26,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "DONE", "code": "c-inner"}}),
                json!({"id": "d1", "status": "DONE", "code": "c-inner"}),
            ),
            inner_p2002.to_string(),
            rollback(
                2,
                2,
                Some(
                    json!({"name": "PrismaClientKnownRequestError", "code": "P2002", "message": "unique"}),
                ),
            ),
            commit(2, 1),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-inner"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        !nested_stale.conforms(),
        "{}",
        anabasis::conform::render(&nested_stale)
    );
    assert!(
        nested_stale
            .outside
            .iter()
            .any(|o| o.why.contains("never identified")),
        "{}",
        anabasis::conform::render(&nested_stale)
    );

    // 7. Unclosed transaction (no `commit` or `rollback` event in trace):
    // uncommitted `code = "c-2"` must NOT leak to outside lookups.
    let unclosed = conform_lines(
        &base,
        &[
            create_d1.clone(),
            rolled_back_rename.clone(),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        !unclosed.conforms(),
        "{}",
        anabasis::conform::render(&unclosed)
    );
    assert!(
        unclosed
            .outside
            .iter()
            .any(|o| o.why.contains("never identified")),
        "{}",
        anabasis::conform::render(&unclosed)
    );

    // 8. READ COMMITTED across concurrent tx: `tx 1` runs an unattributed
    // `updateMany` (on another row) and reads `d1` (`code = "c-1"`), then a
    // concurrent autocommit updates `d1` to `code = "c-2"`. `tx 1`'s later
    // lookup by `c-2` must see the newer committed `c-2`, not stale `c-1`.
    let rc_ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.relabel",
                30,
                vec![write(by_id("id"), json!("any"), "OPEN", 31)],
            ),
            process(
                "Doc.sweep",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        write(json!("*"), json!("any"), "OPEN", 22),
                        read("d", "id", 23),
                        write(json!({"code": "code"}), json!("any"), "VOID", 24),
                    ],
                )],
            ),
        ],
    );
    let rc_ok = conform_lines(
        &rc_ir,
        &[
            create_d1.clone(),
            traced_tx(
                2,
                1,
                21,
                22,
                "updateMany",
                json!({"where": {"status": "DONE"}, "data": {"status": "OPEN", "note": "x"}}),
                json!({"count": 1}),
            ),
            traced_tx(
                2,
                1,
                21,
                23,
                "findUniqueOrThrow",
                json!({"where": {"id": "d1"}}),
                json!({"id": "d1", "status": "NEW", "code": "c-1"}),
            ),
            traced(
                3,
                31,
                "Doc",
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN", "code": "c-2"}}),
                json!({"id": "d1", "status": "OPEN", "code": "c-2"}),
            ),
            traced_tx(
                2,
                1,
                21,
                24,
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
            commit(2, 1),
        ],
    );
    assert!(rc_ok.conforms(), "{}", anabasis::conform::render(&rc_ok));

    // 9. Nested write on another model inside a modeled-rollback tx followed
    // by a read of `d1` inside the same tx: read-your-own-write `c-2` must not
    // leak after rollback.
    let nested_model_ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
            process(
                "Doc.via_folder",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        json!({"op": "havoc", "entity": "Doc", "at": at(22)}),
                        read("d", "id", 23),
                        json!({"op": "throw", "at": at(24)}),
                    ],
                )],
            ),
        ],
    );
    let folder_nested = json!({
        "anabasis": 1, "ev": "query", "run": 2, "tx": 1, "model": "Folder", "op": "update",
        "args": {"where": {"id": "f1"}, "data": {"docs": {"update": {"where": {"id": "d1"}, "data": {"code": "c-2"}}}}},
        "result": {"id": "f1"},
        "site": [format!("{TRACE_ROOT}/src/doc.ts:22:20")],
        "txSite": [format!("{TRACE_ROOT}/src/doc.ts:21:20")]
    })
    .to_string();
    let nested_rollback = conform_lines(
        &nested_model_ir,
        &[
            create_d1.clone(),
            folder_nested,
            traced_tx(
                2,
                1,
                21,
                23,
                "findUniqueOrThrow",
                json!({"where": {"id": "d1"}}),
                json!({"id": "d1", "status": "NEW", "code": "c-2"}),
            ),
            rollback(
                2,
                1,
                Some(json!({"name": "ConflictException", "code": null, "message": "abort"})),
            ),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        !nested_rollback.conforms(),
        "{}",
        anabasis::conform::render(&nested_rollback)
    );
    assert!(
        nested_rollback
            .outside
            .iter()
            .any(|o| o.why.contains("never identified")),
        "{}",
        anabasis::conform::render(&nested_rollback)
    );

    // 10. Dirty committing transaction that locks `d1` via `updateMany` by id
    // and then reads `d1` (revealing `code = "c-1"`): after `Commit`, `c-1` is
    // still tracked for later lookups.
    let lock_read_ir = ir(
        &[],
        vec![
            process(
                "Doc.open_and_read",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        write(by_id("id"), json!("any"), "OPEN", 22),
                        read("d", "id", 23),
                    ],
                )],
            ),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
        ],
    );
    let lock_read_ok = conform_lines(
        &lock_read_ir,
        &[
            traced_tx(
                1,
                1,
                21,
                22,
                "updateMany",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                json!({"count": 1}),
            ),
            traced_tx(
                1,
                1,
                21,
                23,
                "findUniqueOrThrow",
                json!({"where": {"id": "d1"}}),
                json!({"id": "d1", "status": "OPEN", "code": "c-1"}),
            ),
            commit(1, 1),
            traced(
                2,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        lock_read_ok.conforms(),
        "{}",
        anabasis::conform::render(&lock_read_ok)
    );
    assert_eq!(lock_read_ok.rows[0].steps, 3);

    // 11. Modeled-rollback phantom `create`, concurrent uncommitted `create`,
    // and first-touch `update` inside a tx must not cause false `untold` on
    // lookups of other committed rows.
    let tx_create_ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
            process(
                "Doc.tx_make",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        create(22),
                        json!({"op": "if", "cond": "opaque", "at": at(23),
                               "then": [{"op": "throw", "at": at(24)}]}),
                    ],
                )],
            ),
            process(
                "Doc.tx_open",
                30,
                vec![tx(
                    "read_committed",
                    31,
                    vec![write(by_id("id"), json!("any"), "OPEN", 32)],
                )],
            ),
        ],
    );
    let modeled_phantom = conform_lines(
        &tx_create_ir,
        &[
            traced_tx(
                2,
                1,
                21,
                22,
                "create",
                json!({"data": {}}),
                json!({"id": "d-ghost", "status": "NEW", "code": "c-ghost"}),
            ),
            rollback(
                2,
                1,
                Some(json!({"name": "ConflictException", "code": null, "message": "abort"})),
            ),
            create_d1.clone(),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        modeled_phantom.conforms(),
        "{}",
        anabasis::conform::render(&modeled_phantom)
    );

    let concurrent_create = conform_lines(
        &tx_create_ir,
        &[
            traced_tx(
                1,
                1,
                21,
                22,
                "create",
                json!({"data": {}}),
                json!({"id": "d1", "status": "NEW", "code": "c-1"}),
            ),
            traced(
                2,
                2,
                "Doc",
                "create",
                json!({"data": {}}),
                json!({"id": "d2", "status": "NEW", "code": "c-2"}),
            ),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
            commit(1, 1),
            traced(
                4,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        concurrent_create.conforms(),
        "{}",
        anabasis::conform::render(&concurrent_create)
    );

    let first_touch_update = conform_lines(
        &tx_create_ir,
        &[
            traced_tx(
                1,
                1,
                31,
                32,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN"}}),
                json!({"id": "d1", "status": "OPEN", "code": "c-1"}),
            ),
            traced(
                2,
                2,
                "Doc",
                "create",
                json!({"data": {}}),
                json!({"id": "d2", "status": "NEW", "code": "c-2"}),
            ),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
            commit(1, 1),
        ],
    );
    assert!(
        first_touch_update.conforms(),
        "{}",
        anabasis::conform::render(&first_touch_update)
    );

    // 12. Same-model `upsert` on `d2` with nested write mutating `d1.code`
    // inside a modeled-rollback tx followed by `findUnique(d1)`: `c-2` must
    // not leak globally after rollback.
    let upsert_nested_ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
            process(
                "Doc.upsert_nested",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        json!({"op": "havoc", "entity": "Doc", "at": at(22)}),
                        read("d", "id", 23),
                        json!({"op": "throw", "at": at(24)}),
                    ],
                )],
            ),
        ],
    );
    let upsert_nested = conform_lines(
        &upsert_nested_ir,
        &[
            create_d1.clone(),
            traced(
                4,
                2,
                "Doc",
                "create",
                json!({"data": {}}),
                json!({"id": "d2", "status": "NEW", "code": "c-other"}),
            ),
            traced_tx(
                2,
                1,
                21,
                22,
                "upsert",
                json!({
                    "where": {"id": "d2"},
                    "create": {"id": "d2", "status": "NEW"},
                    "update": {"children": {"update": {"where": {"id": "d1"}, "data": {"code": "c-2"}}}}
                }),
                json!({"id": "d2", "status": "NEW"}),
            ),
            traced_tx(
                2,
                1,
                21,
                23,
                "findUniqueOrThrow",
                json!({"where": {"id": "d1"}}),
                json!({"id": "d1", "status": "NEW", "code": "c-2"}),
            ),
            rollback(
                2,
                1,
                Some(json!({"name": "ConflictException", "code": null, "message": "abort"})),
            ),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        !upsert_nested.conforms(),
        "{}",
        anabasis::conform::render(&upsert_nested)
    );
    assert!(
        upsert_nested
            .outside
            .iter()
            .any(|o| o.why.contains("never identified")),
        "{}",
        anabasis::conform::render(&upsert_nested)
    );

    // 13. `deleteMany` then `create` of the same `id` inside a modeled-rollback
    // tx must not erase the committed `code = "c-1"` globally: a later
    // `updateMany` by `c-1` is still attributed to `d1` (4 steps, never
    // silently dropped or reported as `"never identified"`).
    let del_create_ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
            process(
                "Doc.replace",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        json!({"op": "havoc", "entity": "Doc", "at": at(22)}),
                        create(23),
                        json!({"op": "throw", "at": at(24)}),
                    ],
                )],
            ),
        ],
    );
    let del_create_miss = conform_lines(
        &del_create_ir,
        &[
            create_d1.clone(),
            traced_tx(
                2,
                1,
                21,
                22,
                "deleteMany",
                json!({"where": {"status": "NEW"}}),
                json!({"count": 1}),
            ),
            traced_tx(
                2,
                1,
                21,
                23,
                "create",
                json!({"data": {"id": "d1", "code": "c-2"}}),
                json!({"id": "d1", "status": "NEW", "code": "c-2"}),
            ),
            rollback(
                2,
                1,
                Some(json!({"name": "ConflictException", "code": null, "message": "abort"})),
            ),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1", "status": "OPEN"}, "data": {"status": "VOID"}}),
                json!({"count": 0}),
            ),
        ],
    );
    assert!(
        del_create_miss.conforms(),
        "{}",
        anabasis::conform::render(&del_create_miss)
    );
    assert_eq!(
        del_create_miss.rows[0].steps,
        4,
        "{}",
        anabasis::conform::render(&del_create_miss)
    );
    let del_create_hit = conform_lines(
        &del_create_ir,
        &[
            create_d1.clone(),
            traced_tx(
                2,
                1,
                21,
                22,
                "deleteMany",
                json!({"where": {"status": "NEW"}}),
                json!({"count": 1}),
            ),
            traced_tx(
                2,
                1,
                21,
                23,
                "create",
                json!({"data": {"id": "d1", "code": "c-2"}}),
                json!({"id": "d1", "status": "NEW", "code": "c-2"}),
            ),
            rollback(
                2,
                1,
                Some(json!({"name": "ConflictException", "code": null, "message": "abort"})),
            ),
            traced(
                3,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        del_create_hit.outside.is_empty(),
        "{}",
        anabasis::conform::render(&del_create_hit)
    );
    assert_eq!(del_create_hit.rows[0].steps, 4);

    // 14. Unattributed `updateMany` touching only `status` inside a committed
    // tx followed by `findUniqueOrThrow(d1)` revealing `code = "c-1"`: `c-1`
    // stays known after commit (no false `untold`).
    let unattr_read_ir = ir(
        &[],
        vec![
            process(
                "Doc.sweep_and_read",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        write(json!("*"), json!("any"), "OPEN", 22),
                        read("d", "id", 23),
                    ],
                )],
            ),
            process(
                "Doc.close",
                10,
                vec![write(json!({"code": "code"}), json!("any"), "VOID", 12)],
            ),
        ],
    );
    let unattr_read = conform_lines(
        &unattr_read_ir,
        &[
            traced_tx(
                1,
                1,
                21,
                22,
                "updateMany",
                json!({"where": {"status": "NEW"}, "data": {"status": "OPEN"}}),
                json!({"count": 1}),
            ),
            traced_tx(
                1,
                1,
                21,
                23,
                "findUniqueOrThrow",
                json!({"where": {"id": "d1"}}),
                json!({"id": "d1", "status": "OPEN", "code": "c-1"}),
            ),
            commit(1, 1),
            traced(
                2,
                12,
                "Doc",
                "updateMany",
                json!({"where": {"code": "c-1"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
        ],
    );
    assert!(
        unattr_read.conforms(),
        "{}",
        anabasis::conform::render(&unattr_read)
    );

    // 15. A concurrent unattributed write committing in `tx 2` must not
    // override `tx 1`'s own locked write to `d1.code = "c-2"`.
    let locked_vs_unattr_ir = ir(
        &[],
        vec![
            process("Doc.make", 1, vec![create(2)]),
            process(
                "Doc.bulk",
                30,
                vec![tx(
                    "read_committed",
                    31,
                    vec![write(json!("*"), json!("any"), "OPEN", 32)],
                )],
            ),
            process(
                "Doc.rename_and_close",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        write(by_id("id"), json!("any"), "OPEN", 22),
                        write(json!({"code": "code"}), json!("any"), "VOID", 23),
                    ],
                )],
            ),
        ],
    );
    let locked_vs_unattr = conform_lines(
        &locked_vs_unattr_ir,
        &[
            create_d1,
            traced_tx(
                2,
                2,
                31,
                32,
                "updateMany",
                json!({"where": {"status": "DONE"}, "data": {"status": "OPEN", "code": "c-9"}}),
                json!({"count": 1}),
            ),
            traced_tx(
                3,
                1,
                21,
                22,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "OPEN", "code": "c-2"}}),
                json!({"id": "d1", "status": "OPEN", "code": "c-2"}),
            ),
            commit(2, 2),
            traced_tx(
                3,
                1,
                21,
                23,
                "updateMany",
                json!({"where": {"code": "c-2"}, "data": {"status": "VOID"}}),
                json!({"count": 1}),
            ),
            commit(3, 1),
        ],
    );
    assert!(
        locked_vs_unattr.conforms(),
        "{}",
        anabasis::conform::render(&locked_vs_unattr)
    );
}

// Several rows per entity, foreign keys and symmetry (#39, #23). Entities:
// `Show` and `Seat` (rows only; a seat names its show), `Hold` (ACTIVE or
// GONE, naming its seat), and the promise that no two holds of one seat are
// both ACTIVE.

fn rel(field: &str, entity: &str, line: u32) -> Value {
    json!({"field": field, "entity": entity, "references": "id",
           "at": format!("prisma/schema.prisma:{line}:3")})
}

/// `processes` over Show, Seat and Hold, with the promise over two holds.
fn seats(processes: Vec<Value>) -> Ir {
    let value = json!({
        "ir": 6,
        "entities": [
            {"name": "Hold",
             "status": {"field": "status", "enum": "HoldStatus", "at": "prisma/schema.prisma:30:3"},
             "default": "ACTIVE", "terminal": ["GONE"], "generated": ["id"],
             "states": [
                 {"name": "ACTIVE", "at": "prisma/schema.prisma:24:3"},
                 {"name": "GONE", "at": "prisma/schema.prisma:25:3"},
             ],
             "relations": [rel("seatId", "Seat", 31)]},
            {"name": "Seat", "status": null, "default": null, "terminal": [], "generated": ["id"],
             "states": [], "relations": [rel("showId", "Show", 15)]},
            {"name": "Show", "status": null, "default": null, "terminal": [], "generated": ["id"],
             "states": []},
        ],
        "processes": processes,
        "transition_tables": [],
        "promises": [{
            "name": "one-active-hold-per-seat", "entity": "Hold", "at": "anabasis.promises.ts:1:1",
            "rows": ["a", "b"],
            "holds": {"or": [
                {"cmp": [{"field": "seatId", "row": "a"}, "!=", {"field": "seatId", "row": "b"}]},
                {"cmp": [{"field": "status", "row": "a"}, "!=", "ACTIVE"]},
                {"cmp": [{"field": "status", "row": "b"}, "!=", "ACTIVE"]},
            ]},
        }],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// A show and seats of it.
fn make_show() -> Value {
    process(
        "Shows.create",
        1,
        vec![
            json!({"op": "create", "entity": "Show", "status": {"default": true}, "at": at(2)}),
            json!({"op": "for_each", "bind": "labels[]", "at": at(3), "body": [
                {"op": "create", "entity": "Seat", "status": {"default": true},
                 "set": {"showId": "?"}, "at": at(4)},
            ]}),
        ],
    )
}

/// `hold(seatId)`: reads the seat, looks for an ACTIVE hold of it (`exact`:
/// the IR keeps the whole filter), throws when it finds one, creates one.
/// `lock` goes first in a transaction around the test and the create.
fn hold_with(lock: Option<Value>, exact: bool) -> Value {
    let look_and_create = vec![
        json!({"op": "read", "entity": "Hold", "row": "*", "where": {"in": ["ACTIVE"]},
               "match": [{"field": "seatId", "op": "=", "value": "seatId"}], "exact": exact,
               "bind": "taken", "on_no_match": "noop", "at": at(13)}),
        json!({"op": "if", "cond": {"matched": "taken"}, "at": at(14),
               "then": [{"op": "throw", "at": at(15)}]}),
        json!({"op": "create", "entity": "Hold", "status": {"default": true},
               "set": {"seatId": "seatId"}, "at": at(17)}),
    ];
    let seat = json!({"op": "read", "entity": "Seat", "row": {"id": "seatId"}, "where": "any",
                      "bind": "seat", "on_no_match": "throw", "at": at(11)});
    let body = match lock {
        None => [vec![seat], look_and_create].concat(),
        Some(lock) => vec![
            seat,
            tx("read_committed", 12, [vec![lock], look_and_create].concat()),
        ],
    };
    process("Holds.hold", 10, body)
}

fn hold(lock: Option<Value>) -> Value {
    hold_with(lock, true)
}

fn release() -> Value {
    process(
        "Holds.release",
        20,
        vec![
            json!({"op": "write", "entity": "Hold", "row": {"id": "id"}, "where": {"in": ["ACTIVE"]},
               "to": "GONE", "on_no_match": "noop", "at": at(21)}),
        ],
    )
}

fn lock_show(value: &str) -> Value {
    json!({"op": "lock", "kind": "row", "entity": "Show", "row": {"id": value}, "at": at(12)})
}

/// The report of a check with `rows` rows and symmetry on or off; TLC must
/// agree with everystate on verdicts, locations and states.
fn rows_check(ir: &Ir, rows: u32, symmetry: bool) -> (Report, Vec<(String, Verdict, Vec<u32>)>) {
    let go = |checker| {
        check::check(
            ir,
            &Options {
                checker,
                instances: check::DEFAULT_INSTANCES,
                values: check::DEFAULT_VALUES,
                rows,
                symmetry,
                budget: check::Budget::HOUR,
                scope: check::Scope::default(),
                entity_scopes: Default::default(),
                out: std::env::var_os("ANABASIS_OUT").map(Into::into),
            },
        )
        .unwrap_or_else(|e| panic!("{e:?}"))
    };
    let summary = |r: &Report| {
        r.promises
            .iter()
            .map(|p| {
                let lines = p.per_place().map(|f| f.at.line).collect();
                (p.promise.clone(), p.verdict, lines)
            })
            .collect::<Vec<_>>()
    };
    let report = go(Checker::everystate());
    match Checker::tlc() {
        Ok(tlc) => {
            let reference = go(tlc);
            assert_eq!(
                summary(&reference),
                summary(&report),
                "TLC (left) and everystate (right) disagree"
            );
            let states = |r: &Report| r.promises.iter().map(|p| p.states).collect::<Vec<_>>();
            assert_eq!(states(&reference), states(&report), "state counts differ");
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    let s = summary(&report);
    (report, s)
}

/// Two holds of one seat both find no ACTIVE hold and both create one: the
/// promise over two rows breaks at the create. A model of one row cannot
/// show it.
#[test]
fn two_rows_can_break_a_promise_over_pairs() {
    let (report, summary) = user_check(&seats(vec![make_show(), hold(None), release()]));
    assert_eq!(
        verdict_of(&summary, "one-active-hold-per-seat"),
        (Verdict::Violated, vec![17]),
        "{}",
        check::report::render(&report)
    );
    // Two rows, both created by a hold: one active hold alone keeps it.
    let p = &report.promises[0];
    assert_eq!(p.growth.rows, 2);
    let creates = p
        .per_place()
        .next()
        .expect("a finding")
        .trace()
        .iter()
        .filter(|s| s.at.line == 17)
        .count();
    assert_eq!(creates, 2, "{}", check::report::render(&report));
}

/// The show's row lock, taken by the seat's own `showId`, makes the test and
/// the create one hold at a time per show: the promise holds. This needs the
/// lock on another entity's row, the relation read from the seat (fixed:
/// nothing writes it), and the exact read.
#[test]
fn a_lock_on_the_parent_row_serializes_the_holds_of_its_children() {
    let (report, summary) = user_check(&seats(vec![
        make_show(),
        hold(Some(lock_show("seat.showId"))),
        release(),
    ]));
    assert_eq!(
        verdict_of(&summary, "one-active-hold-per-seat"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// The same lock keyed by an input the client chooses (`showId`), not by the
/// seat's own show: two holds of one seat can lock two shows, and race.
#[test]
fn a_lock_keyed_by_an_unrelated_input_protects_nothing() {
    let (report, summary) = user_check(&seats(vec![
        make_show(),
        hold(Some(lock_show("showId"))),
        release(),
    ]));
    assert_eq!(
        verdict_of(&summary, "one-active-hold-per-seat"),
        (Verdict::Violated, vec![17]),
        "{}",
        check::report::render(&report)
    );
}

/// When something may change the seat's show, `seat.showId` is no fixed
/// value: two reads of one seat may see two shows, and the lock protects
/// nothing.
#[test]
fn a_relation_something_writes_is_no_fixed_value() {
    let move_seat = process(
        "Seats.move",
        30,
        vec![
            json!({"op": "write", "entity": "Seat", "row": {"id": "id"}, "where": "any",
               "set": {"showId": "showId"}, "on_no_match": "throw", "at": at(31)}),
        ],
    );
    let (report, summary) = user_check(&seats(vec![
        make_show(),
        hold(Some(lock_show("seat.showId"))),
        release(),
        move_seat,
    ]));
    assert_eq!(
        verdict_of(&summary, "one-active-hold-per-seat"),
        (Verdict::Violated, vec![17]),
        "{}",
        check::report::render(&report)
    );
}

/// A read whose whole filter the IR keeps (`exact`) finds a committed match
/// when there is one. Without `exact` the read may miss (a filter the IR
/// dropped), and the promise breaks even behind the lock.
#[test]
fn a_read_whose_whole_filter_is_kept_is_exact() {
    let lock = || Some(lock_show("seat.showId"));
    let (_, exact) = user_check(&seats(vec![
        make_show(),
        hold_with(lock(), true),
        release(),
    ]));
    assert_eq!(
        verdict_of(&exact, "one-active-hold-per-seat").0,
        Verdict::Holds
    );
    let (report, loose) = user_check(&seats(vec![
        make_show(),
        hold_with(lock(), false),
        release(),
    ]));
    assert_eq!(
        verdict_of(&loose, "one-active-hold-per-seat"),
        (Verdict::Violated, vec![17]),
        "{}",
        check::report::render(&report)
    );
}

/// Symmetry (#23): the runs of a process, the rows and the ids are
/// interchangeable, so the checker keeps one state per permutation. Verdicts
/// and locations stay, the state count goes down, and TLC and everystate
/// agree on both counts. (`docs/model.md` records 3 rows, which take
/// minutes without symmetry.)
#[test]
fn symmetry_keeps_the_verdict_and_shrinks_the_states() {
    for lock in [None, Some(lock_show("seat.showId"))] {
        let ir = seats(vec![make_show(), hold(lock.clone()), release()]);
        let (with, a) = rows_check(&ir, 2, true);
        let (without, b) = rows_check(&ir, 2, false);
        assert_eq!(a, b, "symmetry changed a verdict");
        let states = |r: &Report| r.promises[0].states;
        assert!(
            states(&with) < states(&without),
            "{} states with symmetry, {} without",
            states(&with),
            states(&without)
        );
        assert_eq!(with.promises[0].growth.rows, 2);
        assert!(with.promises[0].growth.symmetry && !without.promises[0].growth.symmetry);
    }
}

/// The report gives the row bound of the model of a promise over two rows,
/// and one row for every other model.
#[test]
fn the_report_gives_the_row_bound() {
    let (report, _) = rows_check(&seats(vec![make_show(), hold(None), release()]), 2, true);
    assert_eq!(report.promises[0].growth.rows, 2);
    assert!(report.entities.iter().all(|e| e.growth.rows == 1));
    assert_eq!(report.promises[0].growth.by_process[0].0, "Holds.hold");
    let text = check::report::render(&report);
    assert!(text.contains("states: 2 row(s)"), "{text}");
}

// Declared assumptions about a provider (#22): one entity `Pay`, PENDING,
// PAID or FAILED, with an `Int` field `back` (store credit given back), and a
// provider `gw` whose outcome for the row is decided once. Each test was seen
// failing with its rule mutated.

/// `Pay` with the provider `gw` (honest or not), the promise `holds` and the
/// processes given.
fn pay_with(honest: bool, holds: Value, processes: Vec<Value>) -> Ir {
    let value = json!({
        "ir": 6,
        "entities": [{
            "name": "Pay",
            "status": {"field": "status", "enum": "PayStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "PENDING",
            "terminal": ["PAID", "FAILED"],
            "generated": [],
            "states": [
                {"name": "PENDING", "at": "prisma/schema.prisma:2:3"},
                {"name": "PAID", "at": "prisma/schema.prisma:3:3"},
                {"name": "FAILED", "at": "prisma/schema.prisma:4:3"},
            ],
            "fields": [{"name": "back", "at": "prisma/schema.prisma:21:3"}],
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": [{"name": "p", "entity": "Pay", "at": "anabasis.promises.ts:9:1", "holds": holds}],
        "providers": [{"name": "gw", "entity": "Pay", "outcomes": ["PAID", "FAILED"],
                       "honest": honest, "at": "anabasis.promises.ts:5:1"}],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// `gw(p) !== 'PAID' || p.back === 0`: no credit back for a charged card.
fn no_credit_when_charged() -> Value {
    json!({"or": [{"provider": "gw", "not_in": ["PAID"]}, {"cmp": [{"field": "back"}, "=", 0]}]})
}

fn pay(honest: bool, processes: Vec<Value>) -> Ir {
    pay_with(honest, no_credit_when_charged(), processes)
}

/// A process that only creates the row.
fn pay_open() -> Value {
    process("Pay.open", 1, vec![pay_create(2)])
}

fn pay_create(line: u32) -> Value {
    json!({"op": "create", "entity": "Pay", "status": {"default": true}, "set": {"back": 0},
           "at": at(line)})
}

/// `updateMany` of the row `row` from PENDING to `to`, giving the credit
/// back when `credit`.
fn pay_settle(row: &str, to: &str, credit: bool, line: u32) -> Value {
    let set = if credit {
        json!({"back": 1})
    } else {
        json!({})
    };
    json!({"op": "write", "entity": "Pay", "row": {"id": row}, "where": {"in": ["PENDING"]},
           "to": to, "set": set, "on_no_match": "noop", "at": at(line)})
}

/// The provider's webhook about the row `row` (by `event.paymentId`, or
/// another field of the event): PAID settles that row, anything else does
/// `failed`.
fn pay_webhook_about(row: &str, failed: Value) -> Value {
    let mut p = process(
        "Webhook.handle",
        30,
        vec![
            json!({"op": "if", "cond": {"outcome": "event.status", "in": ["PAID"]}, "at": at(31),
                    "then": [pay_settle("event.paymentId", "PAID", false, 32)],
                    "else": [failed]}),
        ],
    );
    p["callback"] = json!({"provider": "gw", "row": {"id": row}, "outcome": "event.status"});
    p
}

fn pay_webhook(failed: Value) -> Value {
    pay_webhook_about("event.paymentId", failed)
}

/// Checkout: creates the row, asks `gw` to charge it, and acts on the
/// answer. `nothing_fails`: no answer counts as a decline (the planted bug
/// of case 39).
fn pay_checkout(nothing_fails: bool) -> Value {
    let failed = vec![pay_settle("id", "FAILED", true, 16)];
    let on_failed = if nothing_fails {
        failed
    } else {
        vec![
            json!({"op": "if", "cond": {"outcome": "o", "in": ["FAILED"]}, "at": at(15),
                    "then": failed}),
        ]
    };
    process(
        "Payments.checkout",
        10,
        vec![
            pay_create(11),
            json!({"op": "ask", "provider": "gw", "row": {"id": "id"}, "bind": "o", "at": at(12)}),
            json!({"op": "if", "cond": {"outcome": "o", "in": ["PAID"]}, "at": at(13),
                   "then": [pay_settle("id", "PAID", false, 14)],
                   "else": on_failed}),
        ],
    )
}

/// A callback says what the provider did only when it is honest; otherwise
/// it may say FAILED for a card the provider charged (the forged case).
/// Mutations seen failing it: an honest callback that says anything, and a
/// callback trusted without `honest`.
#[test]
fn an_honest_callback_says_what_the_provider_did() {
    let fail = pay_settle("event.paymentId", "FAILED", true, 34);
    let (report, honest) = user_check(&pay(true, vec![pay_open(), pay_webhook(fail.clone())]));
    assert_eq!(
        verdict_of(&honest, "p"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
    let (report, forged) = user_check(&pay(false, vec![pay_open(), pay_webhook(fail)]));
    assert_eq!(
        verdict_of(&forged, "p"),
        (Verdict::Violated, vec![5, 34]),
        "{}",
        check::report::render(&report)
    );
}

/// The outcome is decided once: a FAILED for the row never follows a PAID,
/// so a fail that ignores the status is still safe with an honest provider.
/// Mutation seen failing it: a provider that may act again.
#[test]
fn the_provider_decides_once() {
    let fail_anyway = json!({"op": "write", "entity": "Pay", "row": {"id": "event.paymentId"},
        "where": "any", "to": "FAILED", "set": {"back": 1}, "on_no_match": "noop", "at": at(34)});
    let (report, s) = user_check(&pay(true, vec![pay_open(), pay_webhook(fail_anyway)]));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// An honest answer may still be nothing, and the provider may act anyway:
/// taking no answer for a decline breaks the promise (case 39 buggy), at the
/// credit and at the provider's step; waiting for the webhook keeps it (case
/// 39 fixed). Mutation seen failing it: an honest answer that is never
/// nothing.
#[test]
fn an_answer_may_be_nothing_while_the_provider_acts() {
    let fail = pay_settle("event.paymentId", "FAILED", true, 34);
    let (report, buggy) = user_check(&pay(
        true,
        vec![pay_checkout(true), pay_webhook(fail.clone())],
    ));
    assert_eq!(
        verdict_of(&buggy, "p"),
        (Verdict::Violated, vec![5, 16]),
        "{}",
        check::report::render(&report)
    );
    let (report, fixed) = user_check(&pay(true, vec![pay_checkout(false), pay_webhook(fail)]));
    assert_eq!(
        verdict_of(&fixed, "p"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// An honest callback comes only after the provider acted: a PAID webhook
/// cannot settle a row the provider has not charged yet. Mutation seen
/// failing it: a callback that may come first, saying anything.
#[test]
fn an_honest_callback_comes_after_the_provider_acts() {
    let paid_means_charged = json!({"or": [
        {"cmp": [{"field": "status"}, "!=", "PAID"]},
        {"provider": "gw", "in": ["PAID"]}
    ]});
    let ir = pay_with(
        true,
        paid_means_charged,
        vec![
            pay_open(),
            pay_webhook(json!({"op": "throw", "at": at(34)})),
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// Honesty is about the row the provider names: a webhook that reports on
/// one payment and writes another says anything about the one it writes.
/// Mutation seen failing it: the honest word applied whatever row it names.
#[test]
fn an_honest_word_about_another_row_says_anything() {
    let fail = pay_settle("event.paymentId", "FAILED", true, 34);
    let ir = pay(
        true,
        vec![pay_open(), pay_webhook_about("event.otherId", fail)],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![5, 34]),
        "{}",
        check::report::render(&report)
    );
}

/// Conform does not see the provider act: what it did is chosen at the
/// start. A run of an honest provider conforms; a fake one that answers
/// PAID and then sends FAILED for the same payment breaks its declared
/// honesty, and does not. Mutations seen failing it: an honest callback
/// that says anything, and a provider that conform starts as having done
/// nothing (with its action left out).
#[test]
fn conform_holds_a_provider_to_its_declared_honesty() {
    let ir = pay(
        true,
        vec![
            pay_checkout(false),
            pay_webhook(pay_settle("event.paymentId", "FAILED", true, 34)),
        ],
    );
    let run = |webhook_line: u32, to: &str| {
        conform_lines(
            &ir,
            &[
                traced(
                    1,
                    11,
                    "Pay",
                    "create",
                    json!({"data": {"id": "p1"}}),
                    json!({"id": "p1", "status": "PENDING", "back": 0}),
                ),
                traced(
                    1,
                    14,
                    "Pay",
                    "updateMany",
                    json!({"where": {"id": "p1", "status": "PENDING"}, "data": {"status": "PAID"}}),
                    json!({"count": 1}),
                ),
                traced(
                    2,
                    webhook_line,
                    "Pay",
                    "updateMany",
                    json!({"where": {"id": "p1", "status": "PENDING"}, "data": {"status": to}}),
                    json!({"count": 0}),
                ),
            ],
        )
    };
    let honest = run(32, "PAID");
    assert!(honest.conforms(), "{}", anabasis::conform::render(&honest));
    let lying = run(34, "FAILED");
    assert!(!lying.conforms(), "{}", anabasis::conform::render(&lying));
}

/// A test against a value the provider does not declare is about a word the
/// model cannot pin down: both branches. Without that, an adversarial
/// gateway that answers DECLINED (not one of its declared outcomes) would
/// make the branch dead, and the credit it gives back would never be seen.
#[test]
fn a_test_on_an_undeclared_outcome_is_opaque() {
    let checkout = process(
        "Payments.checkout",
        10,
        vec![
            pay_create(11),
            json!({"op": "ask", "provider": "gw", "row": {"id": "id"}, "bind": "o", "at": at(12)}),
            json!({"op": "if", "cond": {"outcome": "o", "in": ["DECLINED"]}, "at": at(13),
                   "then": [pay_settle("id", "FAILED", true, 14)]}),
        ],
    );
    let (report, s) = user_check(&pay(false, vec![checkout]));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![5, 14]),
        "{}",
        check::report::render(&report)
    );
}

/// An honest answer never says a false outcome, but it may be a value that
/// is no outcome at all (`null` on a timeout): code that tests only for
/// `undefined` and takes everything else for a decline breaks the promise.
#[test]
fn an_honest_answer_may_be_no_outcome() {
    let checkout = process(
        "Payments.checkout",
        10,
        vec![
            pay_create(11),
            json!({"op": "ask", "provider": "gw", "row": {"id": "id"}, "bind": "o", "at": at(12)}),
            json!({"op": "if", "cond": {"outcome": "o", "not_in": [null, "PAID"]}, "at": at(13),
                   "then": [pay_settle("id", "FAILED", true, 14)]}),
        ],
    );
    let (report, s) = user_check(&pay(true, vec![checkout]));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![5, 14]),
        "{}",
        check::report::render(&report)
    );
}

// Time and leases (#46): a lease on `Job.leasedAt` for 30 000 ms gives the
// promises `job-lease/after-expiry` and `job-lease/fenced`, checked on an
// abstract clock (`docs/model.md`, "Leases").

/// `Job`: QUEUED, RUNNING, DONE (terminal); the tracked `Int` `token`, the
/// time field `leasedAt`, and the lease `job-lease` on it.
fn job(processes: Vec<Value>) -> Ir {
    let promise = |kind: &str| {
        json!({"name": format!("job-lease/{}", kind.replace('_', "-")), "entity": "Job",
               "at": "anabasis.promises.ts:5:1",
               "lease": {"field": "leasedAt", "ms": 30000, "kind": kind}})
    };
    let value = json!({
        "ir": 6,
        "entities": [{
            "name": "Job",
            "status": {"field": "status", "enum": "JobStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "QUEUED",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "QUEUED", "at": "prisma/schema.prisma:2:3"},
                {"name": "RUNNING", "at": "prisma/schema.prisma:3:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:4:3"},
            ],
            "fields": [{"name": "token", "at": "prisma/schema.prisma:22:3"}],
            "times": [{"name": "leasedAt", "at": "prisma/schema.prisma:21:3"}],
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": [promise("after_expiry"), promise("fenced")],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// Creates a queued job that nobody holds (`leasedAt` null).
fn enqueue() -> Value {
    process(
        "Job.enqueue",
        1,
        vec![
            json!({"op": "create", "entity": "Job", "status": {"default": true},
                     "set": {"token": 0, "leasedAt": null}, "at": at(2)}),
        ],
    )
}

/// A write by id from `from`, taking the lease with the delivery's `attempt`
/// as token; `fence` adds a filter on the token.
fn take_write(from: &str, to: Option<&str>, fence: Option<&str>, line: u32) -> Value {
    let mut w = json!({"op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": [from]},
                       "set": {"token": "attempt", "leasedAt": {"now": true}},
                       "on_no_match": "throw", "at": at(line)});
    if let Some(to) = to {
        w["to"] = json!(to);
    }
    if let Some(v) = fence {
        w["match"] = json!([{"field": "token", "op": "=", "value": v}]);
    }
    w
}

/// Takes a queued job, and ends: its run holds the lease no more, but the
/// lease is still the job's.
fn take() -> Value {
    process(
        "Job.take",
        10,
        vec![take_write("QUEUED", Some("RUNNING"), None, 11)],
    )
}

/// A redelivery of a running job: reads it, refuses one that is not
/// running; with `clock`, refuses while the lease runs; with `fence`, refuses an older delivery and writes only if
/// the token is still the one it read.
fn reclaim(clock: bool, fence: bool) -> Value {
    let mut body = vec![
        json!({"op": "read", "entity": "Job", "row": {"id": "id"}, "where": "any",
               "bind": "j", "on_no_match": "throw", "at": at(21)}),
        // Only a running job is taken over: a queued one is the first take's.
        throw_if(json!({"status": "j", "not_in": ["RUNNING"]}), 23),
    ];
    if clock {
        body.push(throw_if(
            json!({"not": {"elapsed": "j.leasedAt", "ms": 30000}}),
            22,
        ));
    }
    if fence {
        body.push(throw_if(cmp(json!("attempt"), "<=", json!("j.token")), 24));
    }
    body.push(take_write("RUNNING", None, fence.then_some("j.token"), 26));
    process("Job.reclaim", 20, body)
}

/// Takes a queued job and finishes it in the same run; `fence` finishes only
/// while the token is still the run's own.
fn work(fence: bool) -> Value {
    let mut finish = json!({"op": "write", "entity": "Job", "row": {"id": "id"},
                            "where": {"in": ["RUNNING"]}, "to": "DONE", "on_no_match": "noop",
                            "at": at(33)});
    if fence {
        finish["match"] = json!([{"field": "token", "op": "=", "value": "attempt"}]);
    }
    process(
        "Job.work",
        30,
        vec![take_write("QUEUED", Some("RUNNING"), None, 31), finish],
    )
}

/// Case 40's buggy takeover never reads the clock: it takes a lease that has
/// not run out, held by a run that already ended (the lease outlives its
/// run). Seen failing with the after-expiry event removed, and with the
/// holder of a run that ends set to nobody.
#[test]
fn a_takeover_that_never_reads_the_clock_takes_a_live_lease() {
    let (report, summary) = user_check(&job(vec![enqueue(), take(), reclaim(false, false)]));
    assert_eq!(
        verdict_of(&summary, "job-lease/after-expiry"),
        (Verdict::Violated, vec![26]),
        "{}",
        check::report::render(&report)
    );
}

/// Case 40's fixed takeover: the clock read right after the read says the
/// lease ran out, and the write is fenced on the token read with it, so the
/// stamp it overwrites is the one that ran out. Time passes between the read
/// and the test for the stamp and the row alike. Seen failing (a false
/// alarm) with the row left behind when the stamp read in the same step
/// grows, and with a wait that holds whatever the stamp's level.
#[test]
fn a_fenced_takeover_after_the_wait_keeps_the_lease() {
    let (report, summary) = user_check(&job(vec![enqueue(), take(), reclaim(true, true)]));
    assert_eq!(
        verdict_of(&summary, "job-lease/after-expiry"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// Testing the wait on the read is not enough: two redeliveries both read
/// the expired lease, the first takes it, and the second overwrites a lease
/// that just started. Seen failing with the holder not taken by a write of
/// the clock.
#[test]
fn a_wait_tested_on_the_read_needs_a_fence() {
    let (report, summary) = user_check(&job(vec![enqueue(), take(), reclaim(true, false)]));
    assert_eq!(
        verdict_of(&summary, "job-lease/after-expiry"),
        (Verdict::Violated, vec![26]),
        "{}",
        check::report::render(&report)
    );
}

/// Case 40's buggy finish asks only for a RUNNING job: a run whose lease a
/// takeover took still writes DONE. The run's token in the finish's filter
/// stops it. Seen failing with the fenced event removed, and with the run's
/// record of its take reset after the step that took.
#[test]
fn a_finish_without_the_token_writes_after_losing_the_lease() {
    let (report, buggy) = user_check(&job(vec![enqueue(), work(false), reclaim(true, true)]));
    assert_eq!(
        verdict_of(&buggy, "job-lease/fenced"),
        (Verdict::Violated, vec![33]),
        "{}",
        check::report::render(&report)
    );
    let (report, fixed) = user_check(&job(vec![enqueue(), work(true), reclaim(true, true)]));
    assert_eq!(
        verdict_of(&fixed, "job-lease/fenced"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// A test of time the model does not follow is opaque: both branches. A
/// takeover guarded only by one is a violation, never a silent pass.
#[test]
fn a_time_test_the_model_does_not_follow_guards_nothing() {
    let mut opaque = reclaim(false, true);
    opaque["body"]
        .as_array_mut()
        .expect("a body")
        .insert(1, throw_if(json!("opaque"), 22));
    let (report, summary) = user_check(&job(vec![enqueue(), take(), opaque]));
    assert_eq!(
        verdict_of(&summary, "job-lease/after-expiry"),
        (Verdict::Violated, vec![26]),
        "{}",
        check::report::render(&report)
    );
}

/// An instant the extractor cannot read may be the clock: a takeover that
/// writes one over a live lease, without reading the clock, takes it. Seen
/// failing with the holder of an unreadable instant never this run.
#[test]
fn an_unreadable_instant_may_take_the_lease() {
    let mut any = reclaim(false, false);
    let body = any["body"].as_array_mut().expect("a body");
    let last = body.len() - 1;
    body[last]["set"]["leasedAt"] = json!("?");
    let (report, summary) = user_check(&job(vec![enqueue(), take(), any]));
    assert_eq!(
        verdict_of(&summary, "job-lease/after-expiry"),
        (Verdict::Violated, vec![26]),
        "{}",
        check::report::render(&report)
    );
}

/// Code the extractor cannot follow may write the clock over a live lease,
/// for the run it is in. Seen failing with havoc's holder never this run.
#[test]
fn code_the_extractor_cannot_follow_may_take_the_lease() {
    let havoc = process(
        "Job.sync",
        40,
        vec![json!({"op": "havoc", "entity": "Job", "at": at(41)})],
    );
    let (report, summary) = user_check(&job(vec![enqueue(), take(), havoc]));
    assert_eq!(
        verdict_of(&summary, "job-lease/after-expiry"),
        (Verdict::Violated, vec![11, 41]),
        "{}",
        check::report::render(&report)
    );
}

/// A write that touches nothing the model tracks still writes the row: a
/// run that lost the lease and then writes it breaks `fenced`. Seen failing
/// with such writes left out of the fenced model.
#[test]
fn a_write_of_nothing_tracked_after_losing_the_lease_is_not_fenced() {
    let mut w = work(true);
    w["body"][1] = json!({"op": "write", "entity": "Job", "row": {"id": "id"},
                          "where": {"in": ["RUNNING"]}, "on_no_match": "noop", "at": at(33)});
    let (report, summary) = user_check(&job(vec![enqueue(), w, reclaim(true, true)]));
    assert_eq!(
        verdict_of(&summary, "job-lease/fenced"),
        (Verdict::Violated, vec![33]),
        "{}",
        check::report::render(&report)
    );
}

/// A write summary of a leased row is read by the lease's models even when
/// it names no field (a fenced lease asks every write of its row): it is a
/// havoc of the row there, which may take the lease. Seen failing with such
/// a summary left out (the violation only at line 11).
#[test]
fn a_write_summary_of_a_leased_row_naming_no_field_is_a_write() {
    let summary = process(
        "Job.notify",
        40,
        vec![json!({"op": "havoc", "entity": "Job", "fields": [], "at": at(41)})],
    );
    let (report, summary) = user_check(&job(vec![enqueue(), take(), summary]));
    assert_eq!(
        verdict_of(&summary, "job-lease/after-expiry"),
        (Verdict::Violated, vec![11, 41]),
        "{}",
        check::report::render(&report)
    );
}

// #36, the precision pack. Each test pairs the new form with the form the
// IR had before it, so it fails when the rule is mutated back.

/// A write whose filter asks for the status an earlier read saw lands only
/// while the row is still in it: no stale transition, and it is guarded.
#[test]
fn a_compare_and_set_on_a_status_read_earlier_is_a_guard() {
    let advance = |filter: Value| {
        let step = |name: &str, line: u32, allowed: &[&str], to: &str| {
            process(
                name,
                line,
                vec![
                    read("doc", "id", line + 1),
                    guard_throw("doc", allowed, line + 2),
                    write(by_id("id"), filter.clone(), to, line + 4),
                ],
            )
        };
        ir(
            &["id"],
            vec![
                process("Doc.create", 1, vec![create(2)]),
                step("Doc.finish", 10, &["OPEN"], "DONE"),
                step("Doc.void", 20, &["NEW", "OPEN"], "VOID"),
                process(
                    "Doc.open",
                    30,
                    vec![write(by_id("id"), json!({"in": ["NEW"]}), "OPEN", 31)],
                ),
            ],
        )
    };
    let cas = check(&advance(json!({"same_as": "doc"})));
    for promise in [
        Promise::TerminalIsFinal,
        Promise::TransitionIsGuarded,
        Promise::NoStaleTransition,
    ] {
        assert_eq!(
            cas.verdict(promise),
            Verdict::Holds,
            "{promise}\n{}",
            check::report::render(&cas)
        );
    }
    // The filter dropped, as before #36: the same code races.
    let dropped = check(&advance(json!("any")));
    assert_eq!(
        offending(&dropped, Promise::TerminalIsFinal),
        vec![(14, "VOID -> DONE".into()), (24, "DONE -> VOID".into())]
    );
    assert_eq!(
        dropped.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
}

/// A compare-and-set against a read of another row (a name the IR cannot
/// show equal) says nothing about the tracked row's status: when the read
/// is not the tracked row, the write may land on any status.
#[test]
fn a_compare_and_set_against_another_row_guards_nothing() {
    let ir = ir(
        &[],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.finish",
                10,
                vec![
                    read("other", "otherId", 11),
                    guard_throw("other", &["OPEN"], 12),
                    write(by_id("id"), json!({"same_as": "other"}), "DONE", 14),
                ],
            ),
            process(
                "Doc.void",
                20,
                vec![write(by_id("id"), json!({"in": ["NEW"]}), "VOID", 21)],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![(14, "VOID -> DONE".into())],
        "{}",
        check::report::render(&report)
    );
}

/// A compare-and-set against a read no test looks at: the model still holds
/// what that read saw, for the write to compare with (it once read a field
/// the run's record did not have, and the checker stopped).
#[test]
fn a_compare_and_set_keeps_the_read_it_compares_with() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.zap",
                10,
                vec![
                    read("other", "otherId", 11),
                    write(by_id("id"), json!({"same_as": "other"}), "VOID", 12),
                ],
            ),
            process(
                "Doc.finish",
                20,
                vec![write(by_id("id"), json!({"in": ["NEW"]}), "DONE", 21)],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![(12, "DONE -> VOID".into())],
        "{}",
        check::report::render(&report)
    );
}

/// The IR of a row only a write gives a lookup field: `submit` sets `ref`
/// together with OPEN, after claiming the row; `settle` finds it by `ref`.
fn set_later_ir(set_later: &[&str], havoc: bool) -> Ir {
    let mut settle = vec![write(
        json!({"ref": "event.ref"}),
        json!({"in": ["NEW", "OPEN"]}),
        "DONE",
        21,
    )];
    if havoc {
        settle.push(json!({"op": "havoc", "entity": "Doc", "at": at(22)}));
    }
    let mut value = serde_json::to_value(ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.submit",
                10,
                vec![
                    // Claims the row once: a second submit throws here.
                    json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                           "where": {"in": ["NEW"]}, "to": "OPEN", "on_no_match": "throw", "at": at(11)}),
                    json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                           "where": {"not_in": ["VOID"]}, "to": "OPEN", "sets": ["ref"],
                           "on_no_match": "noop", "at": at(12)}),
                ],
            ),
            process("Doc.settle", 20, settle),
        ],
    ))
    .expect("json");
    value["entities"][0]["set_later"] = json!(set_later);
    serde_json::from_value::<Ir>(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// A row named by a field nothing gives a value until a write does (no
/// default, no create sets it) cannot be found by it before that write.
#[test]
fn a_row_named_by_a_field_only_a_write_sets_is_found_after_that_write() {
    let after = check(&set_later_ir(&["ref"], false));
    assert_eq!(
        after.verdict(Promise::TerminalIsFinal),
        Verdict::Holds,
        "{}",
        check::report::render(&after)
    );
    // A lookup that may hit at any time, as before #36: `settle` takes the
    // NEW row to DONE and the late write lands on it.
    let any_time = check(&set_later_ir(&[], false));
    assert_eq!(
        offending(&any_time, Promise::TerminalIsFinal),
        vec![(12, "DONE -> OPEN".into())]
    );
}

/// Code the extractor cannot follow may give the field a value at any time,
/// so the model does not wait for a write, even when the IR lists the field.
/// Here no write gives `ref` a value: only that havoc lets `settle` find the
/// row, and `settle`'s own transition shows it did.
#[test]
fn havoc_lets_a_set_later_field_be_found_at_any_time() {
    let mut value = serde_json::to_value(ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.settle",
                20,
                vec![write(
                    json!({"ref": "event.ref"}),
                    json!({"in": ["DONE"]}),
                    "OPEN",
                    21,
                )],
            ),
            process(
                "Doc.sync",
                30,
                vec![json!({"op": "havoc", "entity": "Doc", "at": at(31)})],
            ),
        ],
    ))
    .expect("json");
    value["entities"][0]["set_later"] = json!(["ref"]);
    let ir: Ir = serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"));
    let report = check(&ir);
    assert!(
        offending(&report, Promise::TerminalIsFinal).contains(&(21, "DONE -> OPEN".into())),
        "{}",
        check::report::render(&report)
    );
}

/// `Acct` with an enum `kind` (DEBIT, FEE) besides its status, and the
/// promise `kind != DEBIT || bal <= 1`. `book` reads the row, refuses one
/// that is not a DEBIT, and adds one to `bal`: as a compare-and-set on
/// `kind` and `bal` (`guarded`), or after the read alone.
fn ledger(guarded: bool, test_kind: bool) -> Ir {
    let label = |v: &str| json!({"label": v});
    let read_kind = json!({"op": "read", "entity": "Acct", "row": {"id": "id"}, "where": "any",
                           "bind": "e", "on_no_match": "throw", "at": at(11)});
    let not_debit = if test_kind {
        json!({"not": {"cmp": ["e.kind", "=", label("DEBIT")]}})
    } else {
        json!("opaque")
    };
    let book = if guarded {
        acct_write(
            json!("any"),
            json!([{"field": "kind", "op": "=", "value": label("DEBIT")},
                   {"field": "bal", "op": "=", "value": 0}]),
            json!({"add": 1}),
            13,
        )
    } else {
        acct_write(json!("any"), json!([]), json!({"add": 1}), 13)
    };
    let create = |kind: &str, line: u32| {
        json!({"op": "create", "entity": "Acct", "status": {"default": true},
               "set": {"bal": 0, "kind": label(kind)}, "at": at(line)})
    };
    let mut value = serde_json::to_value(acct(
        vec![
            json!({"name": "debit-booked-once", "entity": "Acct", "at": "anabasis.promises.ts:1:1",
                   "holds": {"or": [{"cmp": [{"field": "kind"}, "!=", "DEBIT"]},
                                    {"cmp": [{"field": "bal"}, "<=", 1]}]}}),
            json!({"name": "only-debits-book", "entity": "Acct", "at": "anabasis.promises.ts:2:1",
                   "holds": {"or": [{"cmp": [{"field": "kind"}, "=", "DEBIT"]},
                                    {"cmp": [{"field": "bal"}, "=", 0]}]}}),
        ],
        vec![
            process("Acct.debit", 1, vec![create("DEBIT", 2)]),
            process("Acct.fee", 3, vec![create("FEE", 4)]),
            process(
                "Acct.book",
                10,
                vec![read_kind, throw_if(not_debit, 12), book],
            ),
        ],
    ))
    .expect("json");
    value["entities"][0]["fields"] = json!([
        {"name": "kind", "enum": "Kind", "values": ["DEBIT", "FEE"], "at": "prisma/schema.prisma:22:3"},
        {"name": "bal", "at": "prisma/schema.prisma:21:3"},
    ]);
    serde_json::from_value::<Ir>(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// A non-status enum a promise names is tracked: creates set it, a test on
/// a read and a filter of a write see it, and the promise reads it as a
/// discriminator of its own row.
#[test]
fn an_enum_field_discriminates_the_rows_a_promise_constrains() {
    let (_, guarded) = user_check(&ledger(true, true));
    assert_eq!(verdict_of(&guarded, "debit-booked-once").0, Verdict::Holds);
    assert_eq!(verdict_of(&guarded, "only-debits-book").0, Verdict::Holds);
    // A race between the read and the increment books twice.
    let (_, racy) = user_check(&ledger(false, true));
    assert_eq!(
        verdict_of(&racy, "debit-booked-once"),
        (Verdict::Violated, vec![13])
    );
    assert_eq!(verdict_of(&racy, "only-debits-book").0, Verdict::Holds);
    // Without the test on `kind` (an opaque condition, as before #36), a
    // FEE row may be booked too.
    let (_, blind) = user_check(&ledger(false, false));
    assert_eq!(
        verdict_of(&blind, "only-debits-book"),
        (Verdict::Violated, vec![13])
    );
}

// ----- #37: ambient transactions and catch paths --------------------------
//
// Neither pattern needs a new kind of operation: an ambient transaction is a
// `transaction` around the statements its callback sends through the ambient
// client, and a catch that only a non-database call can enter is an `if`
// whose condition is opaque. These tests pin the verdicts the extractor's
// IR for them must give (cases 25 and 26).

/// A debit through the ambient client, as case 25 places an order: the read
/// and its test before `runInTx` opened the transaction race with a second
/// debit even though the transaction locks the row; with the read inside the
/// transaction, after the lock, they do not.
#[test]
fn a_lock_taken_after_the_read_protects_nothing_the_code_tested() {
    let open = process("Acct.open", 1, vec![acct_create(json!(1), 2)]);
    let lock =
        json!({"op": "lock", "kind": "row", "entity": "Acct", "row": {"id": "id"}, "at": at(13)});
    let debit = |read_in_tx: bool| {
        let read = vec![
            acct_read("a", 14),
            throw_if(cmp(json!("a.bal"), "<", json!("amt")), 15),
        ];
        let write = acct_write(json!("any"), json!([]), json!({"sub": "amt"}), 17);
        let mut body = vec![throw_if(cmp(json!("amt"), "<=", json!(0)), 11)];
        if read_in_tx {
            let mut inner = vec![lock.clone()];
            inner.extend(read);
            inner.push(write);
            body.push(tx("read_committed", 12, inner));
        } else {
            body.extend(read);
            body.push(tx("read_committed", 12, vec![lock.clone(), write]));
        }
        process("Acct.debit", 10, body)
    };
    let (report, before) = user_check(&acct(
        vec![floor("bal-floor", 0)],
        vec![open.clone(), debit(false)],
    ));
    assert_eq!(
        verdict_of(&before, "bal-floor"),
        (Verdict::Violated, vec![17]),
        "{}",
        check::report::render(&report)
    );
    let (report, inside) = user_check(&acct(vec![floor("bal-floor", 0)], vec![open, debit(true)]));
    assert_eq!(
        verdict_of(&inside, "bal-floor"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// A charge that tests NEW, calls a provider and, on the catch path the
/// provider's failure opens, voids the row, as case 26 does. A webhook may
/// finish the row in between. A void by id alone overwrites the terminal
/// DONE; a void whose `where` keeps NEW does not.
#[test]
fn a_catch_path_is_one_more_branch_after_the_read() {
    let charge = |filter: Value| {
        process(
            "Doc.charge",
            10,
            vec![
                read("doc", "id", 11),
                guard_throw("doc", &["NEW"], 12),
                json!({"op": "if", "cond": "opaque", "at": at(14), "then": [
                    write(by_id("id"), filter, "VOID", 16),
                    {"op": "throw", "at": at(17)},
                ]}),
            ],
        )
    };
    let webhook = process(
        "Doc.settle",
        20,
        vec![write(by_id("id"), json!({"in": ["NEW"]}), "DONE", 21)],
    );
    let create = process("Doc.create", 1, vec![create(2)]);
    let report = check(&ir(
        &["id"],
        vec![create.clone(), charge(json!("any")), webhook.clone()],
    ));
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![(16, "DONE -> VOID".to_owned())],
        "{}",
        check::report::render(&report)
    );
    assert_eq!(
        offending(&report, Promise::NoStaleTransition),
        vec![(16, "DONE -> VOID".to_owned())]
    );
    assert_eq!(
        offending(&report, Promise::TransitionIsGuarded),
        vec![(16, String::new())]
    );
    let report = check(&ir(
        &["id"],
        vec![create, charge(json!({"in": ["NEW"]})), webhook],
    ));
    for promise in [
        Promise::TerminalIsFinal,
        Promise::TransitionIsGuarded,
        Promise::NoStaleTransition,
    ] {
        assert_eq!(report.verdict(promise), Verdict::Holds, "{promise}");
    }
}

// Constant lookup tables (#44): `OUTCOME_STATUS[outcome]` and
// `NEXT_STEPS[step.type]`, indexed by a value the model does not hold. The
// extractor splits the run on the table's keys (an opaque `if` per key) and
// folds the rest of the run with that key's value, so a later test of the
// looked-up value is decided per branch instead of being opaque. These tests
// pin, on hand-written IR, what that split must keep: the value written and
// the count of rows created stay together on each branch (corpus case 36).

/// `Step`: PENDING, RUNNING, DONE, FAILED (DONE and FAILED terminal), with
/// the `Int` field `deps` (how many steps it created when it finished) and
/// the promise `status = DONE or deps = 0`.
fn steps(processes: Vec<Value>) -> Ir {
    let states: Vec<Value> = ["PENDING", "RUNNING", "DONE", "FAILED"]
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"name": s, "at": format!("prisma/schema.prisma:{}:3", i + 2)}))
        .collect();
    let value = json!({
        "ir": 6,
        "entities": [{
            "name": "Step",
            "status": {"field": "status", "enum": "StepStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "PENDING",
            "terminal": ["DONE", "FAILED"],
            "generated": ["id"],
            "states": states,
            "fields": [{"name": "deps", "at": "prisma/schema.prisma:21:3"}],
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": [{"name": "no-deps-before-done", "entity": "Step",
                      "at": "anabasis.promises.ts:1:1",
                      "holds": {"or": [{"cmp": [{"field": "status"}, "=", "DONE"]},
                                       {"cmp": [{"field": "deps"}, "=", 0]}]}}],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn step_create(line: u32) -> Value {
    json!({"op": "create", "entity": "Step", "status": {"default": true}, "set": {"deps": 0},
           "at": at(line)})
}

/// The finishing write: RUNNING -> `to` (or the status left alone when `to`
/// is `None`, an index outside the table), with `deps` set to `deps`.
fn step_finish(to: Option<&str>, deps: i64, line: u32) -> Value {
    let mut w = json!({"op": "write", "entity": "Step", "row": {"id": "id"},
                       "where": {"in": ["RUNNING"]}, "set": {"deps": deps},
                       "on_no_match": "noop", "at": at(line)});
    if let Some(to) = to {
        w["to"] = json!(to);
    }
    w
}

/// One branch per key: `if (opaque) first else if (opaque) second ...`.
fn split(mut branches: Vec<Vec<Value>>, line: u32) -> Vec<Value> {
    let last = branches.pop().expect("a table has a key");
    branches.into_iter().rev().fold(last, |rest, then| {
        vec![json!({"op": "if", "cond": "opaque", "at": at(line), "then": then, "else": rest})]
    })
}

/// `NEXT_STEPS` has arrays of lengths 1, 2 and 0. `OUTCOME_STATUS` sends
/// SUCCEEDED, FAILED and RETRY to DONE, FAILED and PENDING. `gated` is the
/// fixed twin: the next steps only when the status is DONE.
fn finish(gated: bool, outcome_status: &[Option<&str>]) -> Value {
    let by_outcome = outcome_status
        .iter()
        .map(|to| {
            let by_type = [1, 2, 0]
                .iter()
                .map(|&len| {
                    let len = if gated && *to != Some("DONE") { 0 } else { len };
                    let mut body = vec![step_finish(*to, len, 33)];
                    body.extend((0..len).map(|_| step_create(41)));
                    body
                })
                .collect();
            split(by_type, 32)
        })
        .collect();
    process(
        "StepsService.finish",
        26,
        vec![tx("read_committed", 27, split(by_outcome, 30))],
    )
}

fn plan_processes(finish: Value) -> Vec<Value> {
    vec![
        process("StepsService.startPlan", 10, vec![step_create(12)]),
        process(
            "StepsService.claim",
            14,
            vec![json!({"op": "write", "entity": "Step", "row": {"id": "id"},
                        "where": {"in": ["PENDING"]}, "to": "RUNNING",
                        "on_no_match": "noop", "at": at(16)})],
        ),
        finish,
    ]
}

/// The buggy twin counts the next steps on every branch, so FAILED and
/// PENDING are written with `deps` above zero; the fixed twin, split per key
/// and folded, writes them only with DONE.
#[test]
fn a_split_lookup_keeps_the_written_status_and_the_created_count_together() {
    let table = [Some("DONE"), Some("FAILED"), Some("PENDING")];
    let (report, buggy) = user_check(&steps(plan_processes(finish(false, &table))));
    assert_eq!(
        verdict_of(&buggy, "no-deps-before-done"),
        (Verdict::Violated, vec![33]),
        "{}",
        check::report::render(&report)
    );
    let (report, fixed) = user_check(&steps(plan_processes(finish(true, &table))));
    assert_eq!(
        verdict_of(&fixed, "no-deps-before-done"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// Mutation of the split: the lookup joined over every value (status any of
/// the table's, the count any of the lengths, chosen apart) loses the tie the
/// fixed twin relies on, and raises the false alarm the split exists to avoid.
#[test]
fn a_lookup_joined_over_its_values_loses_the_tie_and_false_alarms() {
    let joined = process(
        "StepsService.finish",
        26,
        vec![tx(
            "read_committed",
            27,
            split(
                ["DONE", "FAILED", "PENDING"]
                    .iter()
                    .map(|to| {
                        split(
                            [0, 1, 2]
                                .iter()
                                .map(|&len| vec![step_finish(Some(to), len, 33)])
                                .collect(),
                            32,
                        )
                    })
                    .collect(),
                30,
            ),
        )],
    );
    let (report, s) = user_check(&steps(plan_processes(joined)));
    assert_eq!(
        verdict_of(&s, "no-deps-before-done"),
        (Verdict::Violated, vec![33]),
        "{}",
        check::report::render(&report)
    );
}

/// A key the table does not have (`outcome` comes from a request body, so
/// its type is no promise) reads `undefined`, and Prisma leaves the status
/// alone: that branch writes no status. It must stay in the model; with the
/// fixed twin's gate it writes `deps = 0` on a RUNNING row, which holds.
#[test]
fn a_key_outside_the_table_writes_no_status() {
    let table = [Some("DONE"), Some("FAILED"), Some("PENDING"), None];
    let (report, fixed) = user_check(&steps(plan_processes(finish(true, &table))));
    assert_eq!(
        verdict_of(&fixed, "no-deps-before-done"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
    let (report, buggy) = user_check(&steps(plan_processes(finish(false, &[None]))));
    assert_eq!(
        verdict_of(&buggy, "no-deps-before-done"),
        (Verdict::Violated, vec![33]),
        "{}",
        check::report::render(&report)
    );
}

// ---------------------------------------------------------------------------
// `Decimal` fields (#38): a tracked field carries its `scale`, the model
// counts units of `10^-scale`, and a literal that is not an integer is
// `{"dec": "0.1"}`.

/// `Purse`: a decimal balance `bal` with `scale` places, no status.
fn purse_at(scale: u32, promises: Vec<Value>, processes: Vec<Value>) -> Ir {
    let value = json!({
        "ir": 12,
        "entities": [{
            "name": "Purse",
            "status": null,
            "default": null,
            "terminal": [],
            "generated": ["id"],
            "states": [],
            "fields": [{"name": "bal", "at": "prisma/schema.prisma:12:3", "type": "decimal", "scale": scale}],
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": promises,
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn purse(promises: Vec<Value>, processes: Vec<Value>) -> Ir {
    purse_at(4, promises, processes)
}

fn purse_floor() -> Value {
    json!({"name": "bal-floor", "entity": "Purse", "at": "anabasis.promises.ts:4:1",
           "holds": {"cmp": [{"field": "bal"}, ">=", 0]}})
}

fn purse_open(line: u32) -> Value {
    json!({"op": "create", "entity": "Purse", "status": {"default": true}, "set": {"bal": 0},
           "at": at(line)})
}

fn purse_read(bind: &str, line: u32) -> Value {
    json!({"op": "read", "entity": "Purse", "row": {"id": "id"}, "where": "any", "bind": bind,
           "on_no_match": "throw", "at": at(line)})
}

fn purse_write(set: Value, line: u32) -> Value {
    json!({"op": "write", "entity": "Purse", "row": {"id": "id"}, "where": "any",
           "set": {"bal": set}, "on_no_match": "throw", "at": at(line)})
}

fn purse_lock(line: u32) -> Value {
    json!({"op": "lock", "kind": "row", "entity": "Purse", "row": {"id": "id"}, "at": at(line)})
}

/// `if (!amt.isFinite() || amt.lte(0)) throw`: only NaN is not equal to
/// itself.
fn refuse_amount(line: u32) -> Value {
    throw_if(
        json!({"or": [{"not": cmp(json!("amt"), "=", json!("amt"))}, cmp(json!("amt"), "<=", json!(0))]}),
        line,
    )
}

fn purse_deposit() -> Value {
    process(
        "Purse.deposit",
        5,
        vec![refuse_amount(6), purse_write(json!({"add": "amt"}), 8)],
    )
}

/// A withdrawal behind a row lock that tests `test` on the balance it read
/// and takes `take`.
fn purse_withdraw_locked(test: Value, take: Value) -> Value {
    process(
        "Purse.withdraw",
        9,
        vec![
            refuse_amount(10),
            tx(
                "read_committed",
                11,
                vec![
                    purse_lock(11),
                    purse_read("w", 12),
                    throw_if(cmp(json!("w.bal"), "<", test), 13),
                    purse_write(take, 15),
                ],
            ),
        ],
    )
}

/// Case 27 in miniature: `balance.lt(amount)` on a read, then `{ decrement:
/// amount }`. Apart, a second debit lands in between; in one transaction
/// behind `FOR UPDATE`, it cannot. Scaled integers follow both: sign only
/// would make the locked debit a false alarm (positive minus positive).
#[test]
fn a_decimal_debit_tested_on_a_read_races_unless_locked() {
    let racy = process(
        "Purse.withdraw",
        9,
        vec![
            refuse_amount(10),
            purse_read("w", 12),
            throw_if(cmp(json!("w.bal"), "<", json!("amt")), 13),
            tx(
                "read_committed",
                14,
                vec![purse_write(json!({"sub": "amt"}), 15)],
            ),
        ],
    );
    let locked = purse_withdraw_locked(json!("amt"), json!({"sub": "amt"}));
    for (debit, expected) in [
        (racy, (Verdict::Violated, vec![15])),
        (locked, (Verdict::Holds, vec![])),
    ] {
        let ir = purse(
            vec![purse_floor()],
            vec![
                process("Purse.open", 1, vec![purse_open(2)]),
                purse_deposit(),
                debit,
            ],
        );
        let (report, s) = user_check(&ir);
        assert_eq!(
            verdict_of(&s, "bal-floor"),
            expected,
            "{}",
            check::report::render(&report)
        );
    }
}

/// Integer and decimal literals count the same units: at one place, a
/// debit that tests `bal < 1` and takes `0.1` keeps the floor; one that
/// tests `bal < 0.1` and takes `1` (ten times as much) breaks it.
#[test]
fn integer_and_decimal_literals_count_the_same_units() {
    for (test, take, expected) in [
        (
            json!(1),
            json!({"sub": {"dec": "0.1"}}),
            (Verdict::Holds, vec![]),
        ),
        (
            json!({"dec": "0.1"}),
            json!({"sub": 1}),
            (Verdict::Violated, vec![15]),
        ),
    ] {
        let ir = purse_at(
            1,
            vec![purse_floor()],
            vec![
                process("Purse.open", 1, vec![purse_open(2)]),
                purse_deposit(),
                purse_withdraw_locked(test.clone(), take.clone()),
            ],
        );
        let (report, s) = user_check(&ir);
        assert_eq!(
            verdict_of(&s, "bal-floor"),
            expected,
            "test {test}, take {take}\n{}",
            check::report::render(&report)
        );
    }
}

/// A literal finer than the unit cannot be held: a test on it goes both
/// ways and a value made from it is any value, and the report says so.
#[test]
fn a_literal_finer_than_the_unit_is_any_value_and_said() {
    let ir = purse_at(
        1,
        vec![purse_floor()],
        vec![
            process("Purse.open", 1, vec![purse_open(2)]),
            purse_deposit(),
            purse_withdraw_locked(json!({"dec": "0.05"}), json!({"sub": {"dec": "0.05"}})),
        ],
    );
    let (report, s) = user_check(&ir);
    let text = check::report::render(&report);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Violated, vec![15]),
        "{text}"
    );
    assert!(text.contains("the code uses 0.05"), "{text}");
}

/// `amount.plus(fee)` is followed exactly: a debit that tests the sum and
/// takes the sum keeps the floor; one that tests the amount alone and takes
/// the sum breaks it. `.negated()` is `0 - x`: adding the negated sum is
/// the same debit.
#[test]
fn plus_and_minus_are_followed_exactly() {
    let total = json!({"plus": ["amt", "fee"]});
    for (test, take, expected) in [
        (
            total.clone(),
            json!({"sub": total.clone()}),
            (Verdict::Holds, vec![]),
        ),
        (
            total.clone(),
            json!({"add": {"minus": [0, total.clone()]}}),
            (Verdict::Holds, vec![]),
        ),
        (
            json!("amt"),
            json!({"sub": total.clone()}),
            (Verdict::Violated, vec![15]),
        ),
    ] {
        let mut withdraw = purse_withdraw_locked(test.clone(), take.clone());
        withdraw["body"].as_array_mut().expect("a body").insert(
            0,
            throw_if(
                json!({"or": [{"not": cmp(json!("fee"), "=", json!("fee"))},
                                  cmp(json!("fee"), "<", json!(0))]}),
                10,
            ),
        );
        let ir = purse(
            vec![purse_floor()],
            vec![
                process("Purse.open", 1, vec![purse_open(2)]),
                purse_deposit(),
                withdraw,
            ],
        );
        let (report, s) = user_check(&ir);
        assert_eq!(
            verdict_of(&s, "bal-floor"),
            expected,
            "test {test}, take {take}\n{}",
            check::report::render(&report)
        );
    }
}

/// A value the extractor cannot follow (`.mul`, a rounding) is
/// any value: a debit that is safe with `{ sub: amt }` breaks the floor
/// once its amount becomes `"?"`.
#[test]
fn a_decimal_value_the_extractor_cannot_follow_is_any_value() {
    for (take, expected) in [
        (json!({"sub": "amt"}), (Verdict::Holds, vec![])),
        (json!({"sub": "?"}), (Verdict::Violated, vec![15])),
    ] {
        let ir = purse(
            vec![purse_floor()],
            vec![
                process("Purse.open", 1, vec![purse_open(2)]),
                purse_deposit(),
                purse_withdraw_locked(json!("amt"), take.clone()),
            ],
        );
        let (report, s) = user_check(&ir);
        assert_eq!(
            verdict_of(&s, "bal-floor"),
            expected,
            "take {take}\n{}",
            check::report::render(&report)
        );
    }
}

/// Every report of a model with a decimal field says what unit values
/// count, and that rounding of finer inputs is not followed.
#[test]
fn a_decimal_model_states_its_unit() {
    let ir = purse(
        vec![purse_floor()],
        vec![
            process("Purse.open", 1, vec![purse_open(2)]),
            purse_deposit(),
        ],
    );
    let (report, _) = user_check(&ir);
    let text = check::report::render(&report);
    assert!(text.contains("values count units of 0.0001"), "{text}");
    assert!(text.contains("is not followed"), "{text}");
}

/// A debit read and written apart, for conform: open, deposit, withdraw.
fn purse_racy() -> Ir {
    purse(
        vec![purse_floor()],
        vec![
            process("Purse.open", 1, vec![purse_open(2)]),
            purse_deposit(),
            process(
                "Purse.withdraw",
                9,
                vec![
                    refuse_amount(10),
                    purse_read("w", 12),
                    throw_if(cmp(json!("w.bal"), "<", json!("amt")), 13),
                    purse_write(json!({"sub": "amt"}), 15),
                ],
            ),
        ],
    )
}

/// A purse trace: 10.5 deposited, read, and the balance the debit left.
fn purse_trace(left: &str) -> Vec<String> {
    let row = |bal: &str| json!({"id": "p1", "bal": bal});
    vec![
        traced(1, 2, "Purse", "create", json!({"data": {}}), row("0")),
        traced(
            2,
            8,
            "Purse",
            "update",
            json!({"where": {"id": "p1"}, "data": {"bal": {"increment": "10.5"}}}),
            row("10.5"),
        ),
        traced(
            3,
            12,
            "Purse",
            "findUniqueOrThrow",
            json!({"where": {"id": "p1"}}),
            row("10.5"),
        ),
        traced(
            3,
            15,
            "Purse",
            "update",
            json!({"where": {"id": "p1"}, "data": {"bal": {"decrement": "10.5"}}}),
            row(left),
        ),
    ]
}

/// Conform reads a decimal the trace writes as text exactly, in the
/// model's unit (coarsened to what the trace shows): a debit that leaves
/// 0 conforms; one that leaves -0.5 took more than the 10.5 it tested
/// against, which no run of the model does.
#[test]
fn conform_reads_decimals_exactly() {
    let ok = conform_lines(&purse_racy(), &purse_trace("0"));
    assert!(ok.conforms(), "{}", anabasis::conform::render(&ok));
    let text = anabasis::conform::render(&ok);
    assert!(text.contains("values count units of"), "{text}");
    let bad = conform_lines(&purse_racy(), &purse_trace("-0.5"));
    assert!(!bad.conforms(), "{}", anabasis::conform::render(&bad));
    assert!(
        bad.rows.iter().all(|r| r.untold.is_empty()),
        "{}",
        anabasis::conform::render(&bad)
    );
}

/// A value finer than the column (`0.00005` at four places) is never
/// rounded: the statement cannot be told, and the verdict is inconclusive.
#[test]
fn conform_never_rounds_a_decimal() {
    let report = conform_lines(&purse_racy(), &purse_trace("0.00005"));
    assert!(!report.conforms(), "{}", anabasis::conform::render(&report));
    assert_eq!(
        report.rows[0].untold.len(),
        1,
        "{}",
        anabasis::conform::render(&report)
    );
}

/// A Decimal may be NaN: `amt.lte(0)` is false on it, so a debit that only
/// tests that, and the balance it read, writes NaN, which breaks
/// `bal.gte(0)`. Testing `isFinite` (`amt = amt`) rules it out.
#[test]
fn a_nan_amount_breaks_a_decimal_promise_unless_ruled_out() {
    for (guard, expected) in [
        (
            throw_if(cmp(json!("amt"), "<=", json!(0)), 10),
            (Verdict::Violated, vec![15]),
        ),
        (refuse_amount(10), (Verdict::Holds, vec![])),
    ] {
        let mut withdraw = purse_withdraw_locked(json!("amt"), json!({"sub": "amt"}));
        withdraw["body"][0] = guard.clone();
        let ir = purse(
            vec![purse_floor()],
            vec![
                process("Purse.open", 1, vec![purse_open(2)]),
                purse_deposit(),
                withdraw,
            ],
        );
        let (report, s) = user_check(&ir);
        assert_eq!(
            verdict_of(&s, "bal-floor"),
            expected,
            "guard {guard}\n{}",
            check::report::render(&report)
        );
    }
}

/// A filter is Postgres's comparison, where NaN is greater than every
/// number: `bal >= NaN` matches no row, so a conditional debit by a NaN
/// amount changes nothing (Decimal.js would say the same; a plain integer
/// comparison with the NaN marker would not).
#[test]
fn a_filter_compares_nan_as_postgres_does() {
    let debit = process(
        "Purse.withdraw",
        9,
        vec![
            throw_if(cmp(json!("amt"), "<=", json!(0)), 10),
            json!({"op": "write", "entity": "Purse", "row": {"id": "id"}, "where": "any",
                   "match": [{"field": "bal", "op": ">=", "value": "amt"}],
                   "set": {"bal": {"sub": "amt"}}, "on_no_match": "noop", "at": at(15)}),
        ],
    );
    let ir = purse(
        vec![purse_floor()],
        vec![
            process("Purse.open", 1, vec![purse_open(2)]),
            purse_deposit(),
            debit,
        ],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// A trace that shows a NaN balance is read as NaN, not as an unknown
/// value: a debit that leaves NaN conforms to a model with no `isFinite`
/// test, and the row's values are told.
#[test]
fn conform_reads_a_nan_balance() {
    let mut ir = serde_json::to_value(purse_racy()).expect("json");
    ir["processes"][2]["body"][0] = throw_if(cmp(json!("amt"), "<=", json!(0)), 10);
    let ir: Ir = serde_json::from_value(ir).expect("IR");
    let report = conform_lines(&ir, &purse_trace("NaN"));
    assert!(report.conforms(), "{}", anabasis::conform::render(&report));
    assert!(
        report.rows.iter().all(|r| r.untold.is_empty()),
        "{}",
        anabasis::conform::render(&report)
    );
}

/// A column that keeps more places than the model's finest unit (Prisma's
/// default `Decimal(65, 30)`) is counted in millionths: the race and its
/// fix read the same as at four places, and the report says the unit.
#[test]
fn a_column_finer_than_the_unit_counts_millionths() {
    let racy = process(
        "Purse.withdraw",
        9,
        vec![
            refuse_amount(10),
            purse_read("w", 12),
            throw_if(cmp(json!("w.bal"), "<", json!("amt")), 13),
            purse_write(json!({"sub": "amt"}), 15),
        ],
    );
    let locked = purse_withdraw_locked(json!("amt"), json!({"sub": "amt"}));
    for (debit, expected) in [
        (racy, (Verdict::Violated, vec![15])),
        (locked, (Verdict::Holds, vec![])),
    ] {
        let ir = purse_at(
            30,
            vec![purse_floor()],
            vec![
                process("Purse.open", 1, vec![purse_open(2)]),
                purse_deposit(),
                debit,
            ],
        );
        let (report, s) = user_check(&ir);
        let text = check::report::render(&report);
        assert_eq!(verdict_of(&s, "bal-floor"), expected, "{text}");
        assert!(text.contains("values count units of 0.000001"), "{text}");
    }
}

/// A nullable number holding null shows no value: the statement is told,
/// not left inconclusive.
#[test]
fn conform_reads_null_as_no_value() {
    let report = conform_lines(&purse_racy(), &purse_trace("0"));
    assert!(report.conforms(), "{}", anabasis::conform::render(&report));
    let mut lines = purse_trace("0");
    let mut read: Value = serde_json::from_str(&lines[2]).expect("json");
    read["result"]["bal"] = Value::Null;
    lines[2] = read.to_string();
    let report = conform_lines(&purse_racy(), &lines);
    assert!(
        report.rows.iter().all(|r| r.untold.is_empty()),
        "{}",
        anabasis::conform::render(&report)
    );
}

/// A literal too large for the model (5000 at six places is 5e9 units,
/// past TLC's 32-bit integers and the NaN marker) is any value, named in a
/// note, and both checkers run.
#[test]
fn a_literal_too_large_for_the_model_is_any_value_and_said() {
    let mut withdraw = purse_withdraw_locked(json!("amt"), json!({"sub": "amt"}));
    withdraw["body"]
        .as_array_mut()
        .expect("a body")
        .insert(1, throw_if(cmp(json!("amt"), ">", json!(5000)), 10));
    let ir = purse_at(
        6,
        vec![purse_floor()],
        vec![
            process("Purse.open", 1, vec![purse_open(2)]),
            purse_deposit(),
            withdraw,
        ],
    );
    let (report, s) = user_check(&ir);
    let text = check::report::render(&report);
    assert_eq!(
        verdict_of(&s, "bal-floor"),
        (Verdict::Holds, vec![]),
        "{text}"
    );
    assert!(text.contains("the code uses 5000"), "{text}");
}

/// In a project with a decimal field, a promise over an `Int` still meets
/// Decimal.js values in the code: an input that is NaN fails `isFinite`
/// (`q = q`), and the write on that branch breaks the promise.
#[test]
fn nan_reaches_a_model_of_an_integer_in_a_decimal_project() {
    let mut ir = serde_json::to_value(purse(vec![], vec![])).expect("json");
    ir["entities"][0]["fields"]
        .as_array_mut()
        .expect("fields")
        .push(json!({"name": "n", "at": "prisma/schema.prisma:13:3"}));
    ir["promises"] = json!([{"name": "n-floor", "entity": "Purse", "at": "anabasis.promises.ts:5:1",
                             "holds": {"cmp": [{"field": "n"}, ">=", 0]}}]);
    ir["processes"] = json!([
        process(
            "Purse.open",
            1,
            vec![
                json!({"op": "create", "entity": "Purse", "status": {"default": true},
                                             "set": {"bal": 0, "n": 0}, "at": at(2)})
            ]
        ),
        process(
            "Purse.fill",
            9,
            vec![
                json!({"op": "if", "cond": {"not": cmp(json!("q"), "=", json!("q"))}, "at": at(10),
                        "then": [{"op": "write", "entity": "Purse", "row": {"id": "id"}, "where": "any",
                                  "set": {"n": {"sub": 1}}, "on_no_match": "throw", "at": at(11)}]})
            ],
        ),
    ]);
    let ir: Ir = serde_json::from_value(ir).expect("IR");
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "n-floor"),
        (Verdict::Violated, vec![11]),
        "{}",
        check::report::render(&report)
    );
}

// Promises about a step and about history (#43): one entity `Job`, QUEUED,
// RUNNING, RETRY, CANCELLED, FAILED, DONE (terminal), with an `Int` field
// `cancellations`. A promise with `"kind": "step"` names `{"field", "row":
// "before" | "after"}`, and `{"ever": e}` asks whether `e` held on the
// committed row at some moment up to now (up to `before`, in a step).

/// `Job` with the promises and processes given.
fn step_job(promises: Vec<Value>, processes: Vec<Value>) -> Ir {
    let states: Vec<Value> = ["QUEUED", "RUNNING", "RETRY", "CANCELLED", "FAILED", "DONE"]
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"name": s, "at": format!("prisma/schema.prisma:{}:3", i + 2)}))
        .collect();
    let value = json!({
        "ir": 12,
        "entities": [{
            "name": "Job",
            "status": {"field": "status", "enum": "JobStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "QUEUED",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": states,
            "fields": [{"name": "cancellations", "at": "prisma/schema.prisma:22:3"}],
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": promises,
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// A write of the status by id, from the statuses in `from`, with the
/// numeric filter and the `set` given.
fn job_write(from: &[&str], to: &str, matches: Value, set: Value, line: u32) -> Value {
    json!({"op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": from}, "to": to,
           "match": matches, "set": set, "on_no_match": "noop", "at": at(line)})
}

fn status_is(row: Option<&str>, status: &str) -> Value {
    match row {
        Some(row) => json!({"cmp": [{"field": "status", "row": row}, "=", status]}),
        None => json!({"cmp": [{"field": "status"}, "=", status]}),
    }
}

/// The processes of corpus case 35; `retry_asks_cancels` is the fix.
fn job_processes(retry_asks_cancels: bool) -> Vec<Value> {
    let retry_match = if retry_asks_cancels {
        json!([{"field": "cancellations", "op": "=", "value": 0}])
    } else {
        json!([])
    };
    vec![
        process(
            "Job.enqueue",
            1,
            vec![
                json!({"op": "create", "entity": "Job", "status": {"default": true},
                        "set": {"cancellations": 0}, "at": at(2)}),
            ],
        ),
        process(
            "Job.start",
            10,
            vec![job_write(
                &["QUEUED", "RETRY"],
                "RUNNING",
                json!([]),
                json!({}),
                11,
            )],
        ),
        process(
            "Job.finish",
            20,
            vec![job_write(&["RUNNING"], "DONE", json!([]), json!({}), 21)],
        ),
        process(
            "Job.fail",
            30,
            vec![job_write(
                &["RUNNING", "CANCELLED"],
                "FAILED",
                json!([]),
                json!({}),
                31,
            )],
        ),
        process(
            "Job.cancel",
            40,
            vec![job_write(
                &["QUEUED", "RETRY", "RUNNING"],
                "CANCELLED",
                json!([]),
                json!({"cancellations": {"add": 1}}),
                41,
            )],
        ),
        process(
            "Job.retry",
            50,
            vec![job_write(&["FAILED"], "RETRY", retry_match, json!({}), 51)],
        ),
    ]
}

/// `cancelled-never-done`: DONE only if never CANCELLED.
fn cancelled_never_done() -> Value {
    json!({"name": "cancelled-never-done", "entity": "Job", "at": "anabasis.promises.ts:2:1",
           "holds": {"or": [{"not": status_is(None, "DONE")},
                            {"not": {"ever": status_is(None, "CANCELLED")}}]}})
}

/// `starts-only-from-the-queue`: into RUNNING only from QUEUED or RETRY, and
/// only if never CANCELLED before.
fn starts_only_from_the_queue() -> Value {
    json!({"name": "starts-only-from-the-queue", "entity": "Job", "kind": "step",
    "at": "anabasis.promises.ts:1:1",
    "holds": {"or": [
        {"not": status_is(Some("after"), "RUNNING")},
        status_is(Some("before"), "RUNNING"),
        {"and": [
            {"or": [status_is(Some("before"), "QUEUED"), status_is(Some("before"), "RETRY")]},
            {"not": {"ever": status_is(None, "CANCELLED")}},
        ]},
    ]}})
}

/// The history leaves the status (CANCELLED -> FAILED), and only `ever`
/// still knows: the retry that ignores the cancel breaks both promises where
/// the job starts and where it finishes. The step promise is checked on the
/// committed row before and after each step, with `ever` up to `before`.
#[test]
fn ever_remembers_a_status_the_row_left() {
    let ir = step_job(
        vec![starts_only_from_the_queue(), cancelled_never_done()],
        job_processes(false),
    );
    let (report, s) = user_check(&ir);
    let render = check::report::render(&report);
    assert_eq!(
        verdict_of(&s, "starts-only-from-the-queue"),
        (Verdict::Violated, vec![11]),
        "{render}"
    );
    assert_eq!(
        verdict_of(&s, "cancelled-never-done"),
        (Verdict::Violated, vec![21]),
        "{render}"
    );
}

/// The fix tests a field no promise names (`cancellations`) in the filter of
/// a write the slice keeps: the slice keeps the field too (backward slicing),
/// so the fixed retry is not a false alarm.
#[test]
fn a_filter_that_decides_a_kept_write_joins_the_slice() {
    let ir = step_job(
        vec![starts_only_from_the_queue(), cancelled_never_done()],
        job_processes(true),
    );
    let (report, s) = user_check(&ir);
    let render = check::report::render(&report);
    assert_eq!(
        verdict_of(&s, "starts-only-from-the-queue"),
        (Verdict::Holds, vec![]),
        "{render}"
    );
    assert_eq!(
        verdict_of(&s, "cancelled-never-done"),
        (Verdict::Holds, vec![]),
        "{render}"
    );
}

/// In a step, `ever` stops at `before`: "cancelled at most once" holds when
/// the job is cancelled once, and breaks at the second cancel.
#[test]
fn in_a_step_ever_stops_before_the_step() {
    let once = json!({"name": "cancelled-at-most-once", "entity": "Job", "kind": "step",
        "at": "anabasis.promises.ts:1:1",
        "holds": {"or": [{"cmp": [{"field": "status", "row": "before"}, "=", {"field": "status", "row": "after"}]},
                         {"not": status_is(Some("after"), "CANCELLED")},
                         {"not": {"ever": status_is(None, "CANCELLED")}}]}});
    let (report, s) = user_check(&step_job(vec![once.clone()], job_processes(true)));
    assert_eq!(
        verdict_of(&s, "cancelled-at-most-once"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
    let (report, s) = user_check(&step_job(vec![once], job_processes(false)));
    assert_eq!(
        verdict_of(&s, "cancelled-at-most-once"),
        (Verdict::Violated, vec![41]),
        "{}",
        check::report::render(&report)
    );
}

/// A create is not a step: a job created as RUNNING breaks no step promise
/// (an ordinary promise speaks about the row as it is created).
#[test]
fn a_create_is_not_a_step() {
    let ir = step_job(
        vec![starts_only_from_the_queue()],
        vec![process(
            "Job.enqueueRunning",
            1,
            vec![json!({"op": "create", "entity": "Job", "status": "RUNNING",
                        "set": {"cancellations": 0}, "at": at(2)})],
        )],
    );
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "starts-only-from-the-queue"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// The history is the committed rows: a transaction that writes CANCELLED
/// and then FAILED (or rolls back) before it commits never stored CANCELLED,
/// so nothing remembers it.
#[test]
fn the_history_is_the_committed_rows() {
    let mut processes = job_processes(false);
    // Cancel becomes a transaction that also stops the attempt.
    processes[4] = process(
        "Job.cancel",
        40,
        vec![tx(
            "read_committed",
            41,
            vec![
                job_write(
                    &["RUNNING"],
                    "CANCELLED",
                    json!([]),
                    json!({"cancellations": {"add": 1}}),
                    42,
                ),
                json!({"op": "write", "entity": "Job", "row": {"id": "id"}, "where": {"in": ["CANCELLED"]},
                       "to": "FAILED", "on_no_match": "noop", "bind": "stopped", "at": at(43)}),
                // When the second write finds nothing, the transaction rolls
                // back: CANCELLED is never committed.
                json!({"op": "if", "cond": {"not": {"matched": "stopped"}}, "at": at(44),
                       "then": [{"op": "throw", "at": at(45)}]}),
            ],
        )],
    );
    // And nothing else reaches CANCELLED.
    processes[3] = process(
        "Job.fail",
        30,
        vec![job_write(&["RUNNING"], "FAILED", json!([]), json!({}), 31)],
    );
    let (report, s) = user_check(&step_job(vec![cancelled_never_done()], processes));
    assert_eq!(
        verdict_of(&s, "cancelled-never-done"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// A row nothing creates may have had any past: its history starts as any
/// value that agrees with the row, so a FAILED job may have been cancelled
/// (no code here cancels it), and the retry that ignores cancels breaks the
/// promise.
#[test]
fn a_row_nothing_creates_may_have_any_past() {
    // Nothing creates the row, and nothing in the code cancels it or leaves
    // CANCELLED: a FAILED job was cancelled only in its unknown past.
    let mut processes = job_processes(false);
    processes[3] = process(
        "Job.fail",
        30,
        vec![job_write(&["RUNNING"], "FAILED", json!([]), json!({}), 31)],
    );
    processes.remove(4);
    processes.remove(0);
    let (report, s) = user_check(&step_job(vec![cancelled_never_done()], processes));
    assert_eq!(
        verdict_of(&s, "cancelled-never-done"),
        (Verdict::Violated, vec![21]),
        "{}",
        check::report::render(&report)
    );
}

/// `ever` inside `ever` is about the moments up to the one the outer `ever`
/// looks at: "never back to QUEUED once it left" breaks only when a write
/// takes a job back to QUEUED.
#[test]
fn ever_nests() {
    let never_back = json!({"name": "never-back-to-queued", "entity": "Job",
    "at": "anabasis.promises.ts:1:1",
    "holds": {"or": [
        {"not": status_is(None, "QUEUED")},
        {"not": {"ever": {"and": [{"not": status_is(None, "QUEUED")},
                                  {"ever": status_is(None, "QUEUED")}]}}},
    ]}});
    let (report, s) = user_check(&step_job(vec![never_back.clone()], job_processes(false)));
    assert_eq!(
        verdict_of(&s, "never-back-to-queued"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
    // The inner `ever` includes the moment the outer one looks at: a RUNNING
    // row was RUNNING at some moment up to itself.
    let same_moment = json!({"name": "running-was-running", "entity": "Job",
    "at": "anabasis.promises.ts:1:1",
    "holds": {"or": [
        {"not": status_is(None, "RUNNING")},
        {"ever": {"and": [status_is(None, "RUNNING"), {"ever": status_is(None, "RUNNING")}]}},
    ]}});
    let (report, s) = user_check(&step_job(vec![same_moment], job_processes(false)));
    assert_eq!(
        verdict_of(&s, "running-was-running"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
    let mut processes = job_processes(false);
    processes.push(process(
        "Job.requeue",
        60,
        vec![job_write(&["FAILED"], "QUEUED", json!([]), json!({}), 61)],
    ));
    let (report, s) = user_check(&step_job(vec![never_back], processes));
    assert_eq!(
        verdict_of(&s, "never-back-to-queued"),
        (Verdict::Violated, vec![61]),
        "{}",
        check::report::render(&report)
    );
}

/// Code the extractor cannot follow may pass through any rows: a job it
/// leaves DONE may have been CANCELLED on the way. It names no row, so the
/// lock and the test before it do not stop it from running again from any
/// state, and the history sees each row it leaves.
#[test]
fn havoc_may_pass_through_any_row() {
    let legacy = process(
        "Job.legacy",
        70,
        vec![tx(
            "read_committed",
            70,
            vec![
                json!({"op": "lock", "kind": "row", "entity": "Job", "row": {"id": "id"}, "at": at(71)}),
                json!({"op": "read", "entity": "Job", "row": {"id": "id"}, "where": "any", "bind": "a",
                       "on_no_match": "throw", "at": at(72)}),
                guard_throw("a", &["QUEUED"], 73),
                json!({"op": "havoc", "entity": "Job", "at": at(75)}),
            ],
        )],
    );
    let processes = vec![job_processes(false).remove(0), legacy];
    let (report, s) = user_check(&step_job(vec![cancelled_never_done()], processes));
    assert_eq!(
        verdict_of(&s, "cancelled-never-done"),
        (Verdict::Violated, vec![75]),
        "{}",
        check::report::render(&report)
    );
}

/// A field only a filter brings in (an optimistic-lock counter the promise
/// does not name) may leave the range before the step that breaks the
/// promise: the promise is then checked without it, and the violation four
/// counted writes away is still found.
#[test]
fn a_filter_field_that_leaves_the_range_does_not_hide_a_violation() {
    let counted = |from: &str, to: &str, line: u32| {
        job_write(
            &[from],
            to,
            json!([{"field": "cancellations", "op": ">=", "value": 0}]),
            json!({"cancellations": {"add": 1}}),
            line,
        )
    };
    let processes = vec![
        job_processes(false).remove(0),
        process("Job.a", 10, vec![counted("QUEUED", "RUNNING", 11)]),
        process("Job.b", 20, vec![counted("RUNNING", "RETRY", 21)]),
        process("Job.c", 30, vec![counted("RETRY", "FAILED", 31)]),
        process("Job.d", 40, vec![counted("FAILED", "DONE", 41)]),
    ];
    let never_done = json!({"name": "never-done", "entity": "Job", "at": "anabasis.promises.ts:1:1",
        "holds": {"not": status_is(None, "DONE")}});
    let (report, s) = user_check(&step_job(vec![never_done], processes));
    let text = check::report::render(&report);
    assert_eq!(
        verdict_of(&s, "never-done"),
        (Verdict::Violated, vec![41]),
        "{text}"
    );
    assert!(
        report.promises[0]
            .notes
            .iter()
            .any(|n| n.contains("checked again without it")),
        "{text}"
    );
}

/// An IR read from a file is refused when a field names a row the promise
/// does not have, or `ever` or a provider is where the model does not
/// compute them: checked, it would read another row without a word.
#[test]
fn an_ir_whose_fields_name_rows_the_promise_lacks_is_refused() {
    let parse = |kind: Option<&str>, rows: Value, holds: Value| {
        let mut promise = json!({"name": "p", "entity": "Job", "at": "anabasis.promises.ts:1:1",
                                 "rows": rows, "holds": holds});
        if let Some(k) = kind {
            promise["kind"] = json!(k);
        }
        let value = json!({
            "ir": 12,
            "entities": [{
                "name": "Job",
                "status": {"field": "status", "enum": "JobStatus", "at": "prisma/schema.prisma:20:3"},
                "default": "QUEUED", "terminal": ["DONE"], "generated": ["id"],
                "states": [{"name": "QUEUED", "at": "prisma/schema.prisma:2:3"},
                           {"name": "DONE", "at": "prisma/schema.prisma:3:3"}],
            }],
            "processes": [], "transition_tables": [], "promises": [promise], "uncovered": [],
        });
        serde_json::from_value::<Ir>(value)
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    let on = |row: Option<&str>| match row {
        Some(r) => json!({"cmp": [{"field": "status", "row": r}, "=", "DONE"]}),
        None => json!({"cmp": [{"field": "status"}, "=", "DONE"]}),
    };
    // Accepted: what the parser writes.
    assert_eq!(parse(None, json!([]), on(None)), Ok(()));
    assert_eq!(
        parse(
            Some("step"),
            json!([]),
            json!({"or": [on(Some("before")), on(Some("after"))]})
        ),
        Ok(())
    );
    assert_eq!(
        parse(
            None,
            json!(["a", "b"]),
            json!({"or": [on(Some("a")), on(Some("b"))]})
        ),
        Ok(())
    );
    assert_eq!(parse(None, json!([]), json!({"ever": on(None)})), Ok(()));
    // Refused.
    for (kind, rows, holds, why) in [
        (None, json!(["a", "b"]), on(Some("c")), "names no row"),
        (
            None,
            json!(["a", "b", "c"]),
            on(Some("a")),
            "two different rows",
        ),
        (None, json!(["a", "a"]), on(Some("a")), "two different rows"),
        (Some("step"), json!([]), on(Some("later")), "names no row"),
        (Some("step"), json!([]), on(None), "names no row"),
        (None, json!([]), on(Some("before")), "names no row"),
        (
            None,
            json!([]),
            json!({"ever": on(Some("before"))}),
            "names no row",
        ),
        (
            None,
            json!(["a", "b"]),
            json!({"ever": on(None)}),
            "cannot ask `ever`",
        ),
        (
            Some("step"),
            json!([]),
            json!({"provider": "g", "in": ["A"]}),
            "provider",
        ),
    ] {
        let got = parse(kind, rows.clone(), holds.clone());
        assert!(
            got.as_ref().is_err_and(|e| e.contains(why)),
            "{kind:?} {rows} {holds}: {got:?}"
        );
    }
}

// #45, outbox causality and calls as events. One entity `Ord` (PENDING or
// PAID), a child `Box` and an outbox `Msg`, both with a foreign key `ordId`
// to `Ord`; promises count the boxes of an order, or the calls to `Api.send`.

fn ord_ir(holds: Value, processes: Vec<Value>) -> Ir {
    let rel = |line: u32| {
        json!([{"field": "ordId", "entity": "Ord", "references": "id",
                "at": format!("prisma/schema.prisma:{line}:3")}])
    };
    let value = json!({
        "ir": 9,
        "entities": [
            {"name": "Ord",
             "status": {"field": "status", "enum": "OrdStatus", "at": "prisma/schema.prisma:20:3"},
             "default": "PENDING", "terminal": ["PAID"], "generated": ["id"],
             "states": [{"name": "PENDING", "at": "prisma/schema.prisma:2:3"},
                        {"name": "PAID", "at": "prisma/schema.prisma:3:3"}],
             "fields": [{"name": "tries", "at": "prisma/schema.prisma:21:3"}]},
            {"name": "Msg", "status": null, "states": [], "default": null, "terminal": [],
             "generated": ["id"], "relations": rel(31)},
            {"name": "Box", "status": null, "states": [], "default": null, "terminal": [],
             "generated": ["id"], "relations": rel(41)},
        ],
        "processes": processes,
        "transition_tables": [],
        "promises": [{"name": "p", "entity": "Ord", "at": "anabasis.promises.ts:1:1", "holds": holds}],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// `rows<Box>((b) => b.ordId === o.id).count() <= n`.
fn boxes_at_most(n: i64) -> Value {
    json!({"cmp": [{"count": {"entity": "Box", "field": "ordId"}}, "<=", n]})
}

fn ord_create() -> Value {
    json!({"op": "create", "entity": "Ord", "status": {"default": true}, "set": {"tries": 0}, "at": at(2)})
}

/// Pays a pending order and writes its message in one transaction; with
/// `rolls_back`, the transaction always throws at its end.
fn pay_ord(rolls_back: bool) -> Value {
    let mut body = vec![
        json!({"op": "write", "entity": "Ord", "row": {"id": "id"}, "where": {"in": ["PENDING"]},
               "to": "PAID", "on_no_match": "noop", "bind": "paid", "at": at(11)}),
        throw_if(json!({"not": {"matched": "paid"}}), 12),
        json!({"op": "create", "entity": "Msg", "status": {"default": true},
               "set": {"ordId": "id"}, "tags": {"topic": "paid"}, "at": at(14)}),
    ];
    if rolls_back {
        // One more statement first: others may run while the message is
        // written and not committed.
        body.push(
            json!({"op": "read", "entity": "Ord", "row": {"id": "id"}, "where": "any",
                         "bind": "again", "on_no_match": "throw", "at": at(15)}),
        );
        body.push(json!({"op": "throw", "at": at(16)}));
    }
    process("Ord.pay", 10, vec![tx("read_committed", 10, body)])
}

/// The consumer: in a transaction, a marker on the message's id when
/// `marked`, then a box for the message's order; fed by the outbox when
/// `linked`. With `rolls_back`, its transaction always throws at its end.
fn ship(linked: bool, marked: bool, rolls_back: bool) -> Value {
    ship_as("Ship.on", linked, marked, rolls_back)
}

fn ship_as(id: &str, linked: bool, marked: bool, rolls_back: bool) -> Value {
    let make = json!({"op": "create", "entity": "Box", "status": {"default": true},
                      "set": {"ordId": "m.ordId"}, "at": at(24)});
    let mut body = if marked {
        vec![
            json!({"op": "claim", "entity": "Seen", "key": {"msgId": "m.id"}, "bind": "fresh", "at": at(22)}),
            json!({"op": "if", "cond": {"matched": "fresh"}, "at": at(23), "then": [make]}),
        ]
    } else {
        vec![make]
    };
    if rolls_back {
        body.push(json!({"op": "throw", "at": at(25)}));
    }
    let mut p = json!({"id": id, "trigger": {"kind": "message", "transport": "kafka", "channel": "paid"},
                       "at": at(20), "body": [tx("read_committed", 21, body)]});
    if linked {
        p["delivery"] = json!({"entity": "Msg", "param": "m", "filter": {"topic": "paid"},
                               "at": "anabasis.promises.ts:2:1"});
    }
    p
}

fn ord_create_proc() -> Value {
    process("Ord.create", 1, vec![ord_create()])
}

/// A consumer fed by the outbox runs only for a message a committed
/// transaction wrote: when the transaction that writes it always rolls
/// back, no box is ever made; when it commits, one is.
#[test]
fn a_message_is_delivered_only_after_its_transaction_commits() {
    let (report, s) = user_check(&ord_ir(
        boxes_at_most(0),
        vec![ord_create_proc(), pay_ord(true), ship(true, false, false)],
    ));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
    let (report, s) = user_check(&ord_ir(
        boxes_at_most(0),
        vec![ord_create_proc(), pay_ord(false), ship(true, false, false)],
    ));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![24]),
        "{}",
        check::report::render(&report)
    );
}

/// The one message of an order may be delivered twice: an unmarked consumer
/// books two boxes, a marked one books one.
#[test]
fn a_marker_on_the_message_id_lets_one_delivery_through() {
    let (report, s) = user_check(&ord_ir(
        boxes_at_most(1),
        vec![ord_create_proc(), pay_ord(false), ship(true, false, false)],
    ));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![24]),
        "{}",
        check::report::render(&report)
    );
    let (report, s) = user_check(&ord_ir(
        boxes_at_most(1),
        vec![ord_create_proc(), pay_ord(false), ship(true, true, false)],
    ));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// A write summary of the outbox is read even when it names no field: a
/// write of a text field the IR does not track may make a row match a
/// consumer's filter, a message the marker has not seen. Seen failing with
/// such a summary left out (the promise held).
#[test]
fn a_write_summary_of_the_outbox_naming_no_field_is_read() {
    let republish = process(
        "Msg.republish",
        30,
        vec![json!({"op": "havoc", "entity": "Msg", "fields": [], "at": at(31)})],
    );
    let (report, s) = user_check(&ord_ir(
        boxes_at_most(1),
        vec![
            ord_create_proc(),
            pay_ord(false),
            ship(true, true, false),
            republish,
        ],
    ));
    assert_eq!(
        verdict_of(&s, "p").0,
        Verdict::Violated,
        "{}",
        check::report::render(&report)
    );
}

/// A consumer with no delivery is free: any message, for any order, so a
/// marker on a message id dedupes nothing that matters, even next to a
/// consumer the outbox feeds.
#[test]
fn a_consumer_with_no_outbox_link_stays_free() {
    let (report, s) = user_check(&ord_ir(
        boxes_at_most(1),
        vec![
            ord_create_proc(),
            pay_ord(false),
            ship(true, true, false),
            ship_as("Ship.free", false, true, false),
        ],
    ));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![24]),
        "{}",
        check::report::render(&report)
    );
}

/// A box counts when its transaction commits: one that always rolls back
/// leaves the count at zero.
#[test]
fn a_counted_row_counts_when_its_transaction_commits() {
    let (report, s) = user_check(&ord_ir(
        boxes_at_most(0),
        vec![ord_create_proc(), pay_ord(false), ship(true, false, true)],
    ));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// `calls(Api.send, (c) => c.ordId === o.id && c.try === o.tries) <= 1`.
fn calls_per_try() -> Value {
    json!({"cmp": [{"calls": {"target": "Api.send", "row": "ordId",
                              "match": [{"arg": "try", "field": "tries"}]}}, "<=", 1]})
}

fn send(line: u32) -> Value {
    json!({"op": "call", "target": "Api.send", "args": {"ordId": "id", "try": "o.tries"}, "at": at(line)})
}

/// A call is an event no rollback undoes, counted per value of the
/// argument the promise compares: two calls with the same try break the
/// promise even when each run rolls back after it; a try that moves on
/// between the calls does not.
#[test]
fn calls_are_counted_per_key_and_no_rollback_undoes_one() {
    let read = json!({"op": "read", "entity": "Ord", "row": {"id": "id"}, "where": "any",
                      "bind": "o", "on_no_match": "throw", "at": at(11)});
    let undone = process(
        "Ord.try",
        10,
        vec![tx(
            "read_committed",
            10,
            vec![read.clone(), send(12), json!({"op": "throw", "at": at(13)})],
        )],
    );
    let (report, s) = user_check(&ord_ir(calls_per_try(), vec![ord_create_proc(), undone]));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![12]),
        "{}",
        check::report::render(&report)
    );
    // Each call moves the try on first, under the row's lock: one call per try.
    let moving = process(
        "Ord.try",
        10,
        vec![tx(
            "read_committed",
            10,
            vec![
                json!({"op": "write", "entity": "Ord", "row": {"id": "id"}, "where": "any",
               "set": {"tries": {"add": 1}}, "on_no_match": "throw", "at": at(11)}),
                json!({"op": "read", "entity": "Ord", "row": {"id": "id"}, "where": "any",
               "bind": "o", "on_no_match": "throw", "at": at(12)}),
                send(13),
            ],
        )],
    );
    let (report, s) = user_check(&ord_ir(calls_per_try(), vec![ord_create_proc(), moving]));
    assert_eq!(
        verdict_of(&s, "p").0,
        Verdict::Holds,
        "{}",
        check::report::render(&report)
    );
}

/// Two counts of the same child model by two foreign keys: a create that
/// sets both counts in both, each through its own key.
#[test]
fn each_count_of_one_child_model_counts_through_its_own_key() {
    let holds = json!({"and": [
        {"cmp": [{"count": {"entity": "Box", "field": "ordId"}}, ">=", 0]},
        {"cmp": [{"count": {"entity": "Box", "field": "retOfId"}}, "<=", 1]},
    ]});
    let mut ir = serde_json::to_value(ord_ir(
        holds,
        vec![ord_create_proc(), pay_ord(false), ship(true, false, false)],
    ))
    .expect("JSON");
    ir["entities"][2]["relations"]
        .as_array_mut()
        .expect("relations")
        .push(json!({"field": "retOfId", "entity": "Ord", "references": "id", "at": "prisma/schema.prisma:42:3"}));
    ir["processes"][2]["body"][0]["body"][0]["set"]["retOfId"] = json!("m.ordId");
    let ir: Ir = serde_json::from_value(ir).unwrap_or_else(|e| panic!("not IR: {e}"));
    let (report, s) = user_check(&ir);
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![24]),
        "{}",
        check::report::render(&report)
    );
}

/// A call is seen at once, before the commit of its transaction: a
/// promise over the status and a count sees the call with the row still
/// as committed before the transaction.
#[test]
fn a_call_is_seen_before_its_transaction_commits() {
    // Not PENDING, or no call yet.
    let holds = json!({"or": [
        {"cmp": [{"field": "status"}, "!=", "PENDING"]},
        {"cmp": [{"calls": {"target": "Api.send", "row": "ordId"}}, "=", 0]},
    ]});
    let pay_then_send = process(
        "Ord.pay",
        10,
        vec![tx(
            "read_committed",
            10,
            vec![
                json!({"op": "write", "entity": "Ord", "row": {"id": "id"}, "where": {"in": ["PENDING"]},
               "to": "PAID", "on_no_match": "noop", "bind": "paid", "at": at(11)}),
                json!({"op": "if", "cond": {"matched": "paid"}, "at": at(12),
               "then": [{"op": "call", "target": "Api.send", "args": {"ordId": "id"}, "at": at(13)}]}),
            ],
        )],
    );
    let (report, s) = user_check(&ord_ir(holds, vec![ord_create_proc(), pay_then_send]));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![13]),
        "{}",
        check::report::render(&report)
    );
}

/// `ever` reads the count of the same moment as the row: a promise that
/// no call was ever made breaks at the call itself.
#[test]
fn ever_reads_the_count_of_the_same_moment() {
    let holds = json!({"not": {"ever": {"cmp": [{"calls": {"target": "Api.send", "row": "ordId"}}, ">=", 1]}}});
    let send_once = process(
        "Ord.pay",
        10,
        vec![
            json!({"op": "write", "entity": "Ord", "row": {"id": "id"}, "where": {"in": ["PENDING"]},
               "to": "PAID", "on_no_match": "noop", "bind": "paid", "at": at(11)}),
            json!({"op": "if", "cond": {"matched": "paid"}, "at": at(12),
               "then": [{"op": "call", "target": "Api.send", "args": {"ordId": "id"}, "at": at(13)}]}),
        ],
    );
    let (report, s) = user_check(&ord_ir(holds, vec![ord_create_proc(), send_once]));
    assert_eq!(
        verdict_of(&s, "p"),
        (Verdict::Violated, vec![13]),
        "{}",
        check::report::render(&report)
    );
}

// Promises over related rows (#40): a model of `Box` that counts its `Item`
// rows. Each test pins one rule of the rewrite (`docs/model.md`, "Related
// rows") and was seen failing with that rule mutated.

/// `Box` (OPEN, SHUT) and its `Item` rows (NEW, DONE), tied by `boxId`.
fn boxes(promises: Vec<Value>, processes: Vec<Value>) -> Ir {
    let value = json!({
        "ir": 10,
        "entities": [
            {
                "name": "Box",
                "status": {"field": "status", "enum": "BoxStatus", "at": "prisma/schema.prisma:20:3"},
                "default": "OPEN",
                "terminal": ["SHUT"],
                "generated": ["id"],
                "states": [
                    {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                    {"name": "SHUT", "at": "prisma/schema.prisma:3:3"},
                ],
            },
            {
                "name": "Item",
                "status": {"field": "status", "enum": "ItemStatus", "at": "prisma/schema.prisma:30:3"},
                "default": "NEW",
                "terminal": ["DONE"],
                "generated": ["id"],
                "states": [
                    {"name": "NEW", "at": "prisma/schema.prisma:6:3"},
                    {"name": "DONE", "at": "prisma/schema.prisma:7:3"},
                ],
                "relations": [
                    {"field": "boxId", "entity": "Box", "references": "id", "at": "prisma/schema.prisma:31:3"}
                ],
            },
        ],
        "processes": processes,
        "transition_tables": [],
        "promises": promises,
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// The items of the box, those with a status in `states` when given.
fn items(states: Option<&[&str]>) -> Value {
    match states {
        // Every item, through a filter that passes them all: a plain count
        // is #45's model, and these tests are about #40's rewrite.
        None => items(Some(&["NEW", "DONE"])),
        Some(s) => {
            let tests: Vec<Value> = s
                .iter()
                .map(|x| json!({"cmp": [{"field": "status"}, "=", x]}))
                .collect();
            json!({"count": {"entity": "Item", "field": "boxId", "where": {"or": tests}}})
        }
    }
}

fn box_promise(name: &str, holds: Value) -> Value {
    json!({"name": name, "entity": "Box", "at": "anabasis.promises.ts:1:1", "holds": holds})
}

fn open_box(line: u32) -> Value {
    process(
        "open",
        line,
        vec![json!({"op": "create", "entity": "Box", "status": {"default": true}, "at": at(line)})],
    )
}

fn add_item(link: &str, line: u32) -> Value {
    json!({"op": "create", "entity": "Item", "status": {"default": true}, "set": {"boxId": link}, "at": at(line)})
}

fn count_items(bind: &str, filter: Value, line: u32) -> Value {
    json!({"op": "aggregate", "entity": "Item", "where": filter,
           "match": [{"field": "boxId", "op": "=", "value": "boxId"}], "bind": bind, "at": at(line)})
}

fn lock_box(line: u32) -> Value {
    json!({"op": "lock", "kind": "row", "entity": "Box", "row": {"id": "boxId"}, "at": at(line)})
}

/// Each run counts its own uncommitted item and no other one; and since
/// the items take no lock on the box, two runs can both count before either
/// commits: the commit is a step of its own (mutation: fold it into the last
/// statement, as for a write that holds the row's lock, and the race is
/// gone). A lock on the box keeps the second count after the first commit.
#[test]
fn a_count_sees_its_own_pending_rows_and_commits_apart() {
    let add = |lock: bool| {
        let mut body = Vec::new();
        if lock {
            body.push(lock_box(9));
        }
        body.extend([
            add_item("boxId", 10),
            count_items("n", json!("any"), 11),
            throw_if(cmp(json!("n"), ">", json!(1)), 12),
        ]);
        process("add", 8, vec![tx("read_committed", 8, body)])
    };
    let promise = || box_promise("one-item", json!({"cmp": [items(None), "<=", 1]}));
    let (report, open) = user_check(&boxes(vec![promise()], vec![open_box(2), add(false)]));
    assert_eq!(
        verdict_of(&open, "one-item"),
        (Verdict::Violated, vec![11]),
        "{}",
        check::report::render(&report)
    );
    let (report, locked) = user_check(&boxes(vec![promise()], vec![open_box(2), add(true)]));
    assert_eq!(
        verdict_of(&locked, "one-item"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// Creating an item locks the item, not the box (the database's key share
/// does not block a status write). A run creates an item, reads the box and
/// rolls back unless it is OPEN; the box may be shut after that read and
/// before the commit, which then lands an item in a shut box (mutation: the
/// rewritten write takes the box's lock, so the shut waits for the commit,
/// and only the shut is a violation).
#[test]
fn a_related_row_takes_no_lock_on_the_promise_row() {
    let add = process(
        "add",
        20,
        vec![tx(
            "read_committed",
            20,
            vec![
                add_item("boxId", 21),
                json!({"op": "read", "entity": "Box", "row": {"id": "boxId"}, "where": "any",
                       "bind": "b", "on_no_match": "throw", "at": at(22)}),
                guard_throw("b", &["OPEN"], 23),
            ],
        )],
    );
    let shut = process(
        "shut",
        30,
        vec![
            json!({"op": "write", "entity": "Box", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
                    "to": "SHUT", "on_no_match": "noop", "at": at(30)}),
        ],
    );
    let promise = box_promise(
        "shut-is-empty",
        json!({"or": [{"cmp": [{"field": "status"}, "!=", "SHUT"]}, {"cmp": [items(None), "=", 0]}]}),
    );
    let (report, s) = user_check(&boxes(vec![promise], vec![open_box(2), add, shut]));
    assert_eq!(
        verdict_of(&s, "shut-is-empty"),
        (Verdict::Violated, vec![22, 30]),
        "{}",
        check::report::render(&report)
    );
}

/// A count of a box that exists always finds it: no DONE item is ever
/// made, so the box is never shut (mutation: let the count miss like any
/// read, and the test on it is opaque).
#[test]
fn a_count_misses_only_a_row_that_is_not_there() {
    let settle = process(
        "settle",
        40,
        vec![
            count_items("d", json!({"in": ["DONE"]}), 40),
            json!({"op": "if", "cond": cmp(json!("d"), ">", json!(0)), "at": at(41), "then": [
                json!({"op": "write", "entity": "Box", "row": {"id": "boxId"}, "where": {"in": ["OPEN"]},
                       "to": "SHUT", "on_no_match": "noop", "at": at(42)})
            ]}),
        ],
    );
    let promise = box_promise(
        "shut-has-done",
        json!({"or": [{"cmp": [{"field": "status"}, "!=", "SHUT"]}, {"cmp": [items(Some(&["DONE"])), ">", 0]}]}),
    );
    let (report, s) = user_check(&boxes(vec![promise], vec![open_box(2), settle]));
    assert_eq!(
        verdict_of(&s, "shut-has-done"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// An item leaves the NEW count only when some item is counted there
/// (mutation: drop the guard, and a count goes below zero, which no set of
/// rows has).
#[test]
fn a_related_row_leaves_a_count_only_when_one_is_counted() {
    let done = process(
        "done",
        50,
        vec![
            json!({"op": "write", "entity": "Item", "row": {"id": "itemId"}, "where": {"in": ["NEW"]},
                    "to": "DONE", "on_no_match": "noop", "at": at(50)}),
        ],
    );
    let promise = box_promise(
        "not-negative",
        json!({"cmp": [items(Some(&["NEW"])), ">=", 0]}),
    );
    let (report, s) = user_check(&boxes(vec![promise], vec![open_box(2), done]));
    assert_eq!(
        verdict_of(&s, "not-negative"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// A box the code creates has no items yet: a shut box with no item
/// keeps the promise (mutation: leave the counts of a new row unset, any
/// value, and it is broken at the shut).
#[test]
fn a_new_row_has_no_related_rows() {
    let shut = process(
        "shut",
        30,
        vec![
            json!({"op": "write", "entity": "Box", "row": {"id": "id"}, "where": "any",
                    "to": "SHUT", "on_no_match": "noop", "at": at(30)}),
        ],
    );
    let promise = box_promise(
        "shut-is-empty",
        json!({"or": [{"cmp": [{"field": "status"}, "!=", "SHUT"]}, {"cmp": [items(None), "=", 0]}]}),
    );
    let (report, s) = user_check(&boxes(vec![promise], vec![open_box(2), shut]));
    assert_eq!(
        verdict_of(&s, "shut-is-empty"),
        (Verdict::Holds, vec![]),
        "{}",
        check::report::render(&report)
    );
}

/// Taking an item out of a count inside a transaction would need the item's
/// lock to stay correct while pending: the model does not follow it, and
/// anything may happen to the box there (mutation: apply it as outside a
/// transaction, and the count is trusted although the run may roll back).
#[test]
fn a_pending_take_from_a_count_is_not_followed() {
    let done = process(
        "done",
        50,
        vec![tx(
            "read_committed",
            50,
            vec![
                json!({"op": "write", "entity": "Item", "row": {"id": "itemId"}, "where": {"in": ["NEW"]},
                        "to": "DONE", "on_no_match": "noop", "at": at(51)}),
            ],
        )],
    );
    let promise = box_promise(
        "not-negative",
        json!({"cmp": [items(Some(&["NEW"])), ">=", 0]}),
    );
    let (report, s) = user_check(&boxes(vec![promise], vec![open_box(2), done]));
    assert_eq!(
        verdict_of(&s, "not-negative"),
        (Verdict::Violated, vec![51]),
        "{}",
        check::report::render(&report)
    );
}

/// A count this model does not stand for (its filter is no term's) is a
/// number nobody knows, new in each iteration of a loop: the review of #40
/// found it taken as an input fixed for the whole run. One run at a time
/// fills a box it finds OPEN and empty (a later run stops at that guard),
/// adding an item or shutting the box in each iteration by such a count:
/// only a run that takes both branches shuts a box with an item in it.
#[test]
fn a_count_no_term_stands_for_is_any_value_each_time() {
    let fill = process(
        "fill",
        60,
        vec![
            json!({"op": "read", "entity": "Box", "row": {"id": "boxId"}, "where": "any",
                   "bind": "b", "on_no_match": "throw", "at": at(60)}),
            guard_throw("b", &["OPEN"], 61),
            count_items("g", json!({"in": ["NEW"]}), 62),
            throw_if(cmp(json!("g"), ">", json!(0)), 63),
            json!({"op": "for_each", "bind": "x", "at": at(65), "body": [
            count_items("n", json!({"in": ["DONE"]}), 66),
            json!({"op": "if", "cond": cmp(json!("n"), ">", json!(0)), "at": at(67),
                   "then": [add_item("boxId", 68)],
                   "else": [json!({"op": "write", "entity": "Box", "row": {"id": "boxId"},
                                   "where": {"in": ["OPEN"]}, "to": "SHUT", "on_no_match": "noop", "at": at(69)})]})
            ]}),
        ],
    );
    let promise = box_promise(
        "shut-is-empty",
        json!({"or": [{"cmp": [{"field": "status"}, "!=", "SHUT"]}, {"cmp": [items(Some(&["NEW"])), "=", 0]}]}),
    );
    let ir = boxes(vec![promise], vec![open_box(2), fill]);
    let one_run = |checker| {
        check::check(
            &ir,
            &Options {
                checker,
                instances: 1,
                values: check::DEFAULT_VALUES,
                rows: check::DEFAULT_ROWS,
                symmetry: check::DEFAULT_SYMMETRY,
                budget: check::Budget::HOUR,
                scope: check::Scope::default(),
                entity_scopes: Default::default(),
                out: None,
            },
        )
        .unwrap_or_else(|e| panic!("{e:?}"))
    };
    let verdict = |r: &Report| {
        r.promises
            .iter()
            .map(|p| (p.verdict, p.states))
            .collect::<Vec<_>>()
    };
    let report = one_run(Checker::everystate());
    if let Ok(tlc) = Checker::tlc() {
        assert_eq!(
            verdict(&one_run(tlc)),
            verdict(&report),
            "TLC (left) and everystate (right) disagree"
        );
    }
    assert_eq!(
        report.promises[0].verdict,
        Verdict::Violated,
        "{}",
        check::report::render(&report)
    );
}

/// A related write that may match no row (`updateMany` of an item by id and
/// status, its box named by the filter) may change no count: shutting the
/// box after it does not prove a DONE item. The second review of #40 asked
/// for it; the write's miss covers it.
#[test]
fn a_related_write_may_find_no_row() {
    let confirm = process(
        "confirm",
        70,
        vec![
            json!({"op": "write", "entity": "Item", "row": {"id": "itemId"}, "where": {"in": ["NEW"]},
                   "match": [{"field": "boxId", "op": "=", "value": "boxId"}],
                   "to": "DONE", "on_no_match": "noop", "at": at(70)}),
            json!({"op": "write", "entity": "Box", "row": {"id": "boxId"}, "where": {"in": ["OPEN"]},
                   "to": "SHUT", "on_no_match": "noop", "at": at(71)}),
        ],
    );
    let promise = box_promise(
        "shut-has-done",
        json!({"or": [{"cmp": [{"field": "status"}, "!=", "SHUT"]}, {"cmp": [items(Some(&["DONE"])), ">", 0]}]}),
    );
    let (report, s) = user_check(&boxes(vec![promise], vec![open_box(2), confirm]));
    assert_eq!(
        verdict_of(&s, "shut-has-done"),
        (Verdict::Violated, vec![71]),
        "{}",
        check::report::render(&report)
    );
}

/// `Doc.move`: in a transaction, lock the doc's folder (a parent row, by
/// `doc.folderId`), read the doc, refuse one that is not NEW, write DONE.
fn parent_lock_ir() -> Ir {
    let key = json!({"fn": null, "parts": [
        anabasis::ir::parent_lock_text("Doc", "folderId", "Folder", "id"),
        {"row": "Doc", "field": "id", "value": "id"},
    ]});
    ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.move",
                10,
                vec![
                    json!({"op": "transaction", "isolation": "read_committed", "at": at(11), "body": [
                        {"op": "lock", "kind": "key", "key": key, "at": at(12)},
                        read("doc", "id", 13),
                        guard_throw("doc", &["NEW"], 14),
                        write(by_id("id"), json!("any"), "DONE", 16),
                    ]}),
                ],
            ),
        ],
    )
}

/// Trace conformance reads a lock on a parent row as a step of the row whose
/// foreign key the query was given, and of no other row.
#[test]
fn conform_reads_a_lock_on_the_parent_row_by_its_foreign_key() {
    let ir = parent_lock_ir();
    let run = |folder: &str| {
        let lock = json!({"anabasis": 1, "ev": "query", "run": 2, "tx": 1, "model": null, "op": "$queryRaw",
               "args": {"strings": [r#"SELECT id FROM "Folder" WHERE id = "#, " FOR UPDATE"], "values": [folder]},
               "result": [{"id": folder}],
               "site": [format!("{TRACE_ROOT}/src/doc.ts:12:20")],
               "txSite": [format!("{TRACE_ROOT}/src/doc.ts:11:20")]})
        .to_string();
        vec![
            traced(
                1,
                2,
                "Doc",
                "create",
                json!({"data": {"folderId": "f1"}}),
                json!({"id": "d1", "status": "NEW", "folderId": "f1"}),
            ),
            lock,
            traced_tx(
                2,
                1,
                11,
                13,
                "findUniqueOrThrow",
                json!({"where": {"id": "d1"}}),
                json!({"id": "d1", "status": "NEW", "folderId": "f1"}),
            ),
            traced_tx(
                2,
                1,
                11,
                16,
                "update",
                json!({"where": {"id": "d1"}, "data": {"status": "DONE"}}),
                json!({"id": "d1", "status": "DONE", "folderId": "f1"}),
            ),
            commit(2, 1),
        ]
    };
    let own = conform_lines(&ir, &run("f1"));
    assert!(own.conforms(), "{}", anabasis::conform::render(&own));
    // The lock of another folder is not this doc's lock: the model, which
    // takes the doc's lock before its read, cannot show this run.
    let other = conform_lines(&ir, &run("f2"));
    assert!(!other.conforms(), "{}", anabasis::conform::render(&other));
}

/// Two runs that lock the parent of the same doc (its folder, by
/// `doc.folderId`) before their read exclude each other: no stale
/// transition. Without the parent lock in one of them, they race.
#[test]
fn a_lock_on_the_parent_row_excludes_runs_that_take_it() {
    let model = |both: bool| {
        let key = json!({"fn": null, "parts": [
            anabasis::ir::parent_lock_text("Doc", "folderId", "Folder", "id"),
            {"row": "Doc", "field": "id", "value": "id"},
        ]});
        let step = |name: &str, line: u32, to: &str, locked: bool| {
            let mut body = Vec::new();
            if locked {
                body.push(
                    json!({"op": "lock", "kind": "key", "key": key.clone(), "at": at(line + 2)}),
                );
            }
            body.extend([
                read("doc", "id", line + 3),
                guard_throw("doc", &["NEW"], line + 4),
                write(by_id("id"), json!("any"), to, line + 6),
            ]);
            process(
                name,
                line,
                vec![
                    json!({"op": "transaction", "isolation": "read_committed", "at": at(line + 1), "body": body}),
                ],
            )
        };
        ir(
            &["id"],
            vec![
                process("Doc.create", 1, vec![create(2)]),
                step("Doc.finish", 10, "DONE", true),
                step("Doc.void", 20, "VOID", both),
            ],
        )
    };
    let locked = check(&model(true));
    assert_eq!(
        locked.verdict(Promise::NoStaleTransition),
        Verdict::Holds,
        "{}",
        check::report::render(&locked)
    );
    let racy = check(&model(false));
    assert_eq!(
        offending(&racy, Promise::NoStaleTransition),
        vec![(16, "VOID -> DONE".into()), (26, "DONE -> VOID".into())]
    );
}

fn block(label: u32, body: Vec<Value>) -> Value {
    json!({"op": "block", "label": label, "at": at(1), "body": body})
}

/// `if opaque [leave label]`: a place the code may jump past the rest of
/// the block (a `return`, a catch taken).
fn may_leave(label: u32, line: u32) -> Value {
    json!({"op": "if", "cond": "opaque", "at": at(line),
           "then": [{"op": "leave", "label": label, "at": at(1)}]})
}

/// A `leave` goes on after its block (#115): the write after it runs
/// though the rest of the block always throws.
#[test]
fn a_leave_goes_on_after_its_block() {
    let ir = ir(
        &["id"],
        vec![process(
            "Doc.void",
            10,
            vec![
                block(
                    0,
                    vec![may_leave(0, 11), json!({"op": "throw", "at": at(12)})],
                ),
                write(by_id("id"), json!({"in": ["DONE"]}), "VOID", 13),
            ],
        )],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![(13, "DONE -> VOID".into())]
    );
}

/// And skips what follows it in the block: the write there runs only on
/// an OPEN row.
#[test]
fn a_leave_skips_the_rest_of_its_block() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.void",
                5,
                vec![write(by_id("id"), json!({"in": ["NEW"]}), "VOID", 6)],
            ),
            process(
                "Doc.finish",
                10,
                vec![block(
                    0,
                    vec![
                        read("doc", "id", 11),
                        json!({"op": "if", "cond": {"status": "doc", "not_in": ["OPEN"]},
                               "at": at(12), "then": [{"op": "leave", "label": 0, "at": at(1)}]}),
                        write(by_id("id"), json!("any"), "DONE", 13),
                    ],
                )],
            ),
            process(
                "Doc.open",
                20,
                vec![write(by_id("id"), json!({"in": ["NEW"]}), "OPEN", 21)],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TerminalIsFinal),
        vec![],
        "{}",
        check::report::render(&report)
    );
}

/// What a write after a block may rely on holds on every way out of the
/// block: a status tested only where the run did not leave it guards
/// nothing after it.
#[test]
fn a_test_before_a_leave_guards_nothing_after_the_block() {
    let ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Doc.move",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "a"},
                               "at": at(12)}),
                        read("doc", "a", 13),
                        block(0, vec![may_leave(0, 14), guard_throw("doc", &["OPEN"], 15)]),
                        write(by_id("a"), json!("any"), "DONE", 17),
                    ],
                )],
            ),
        ],
    );
    let report = check(&ir);
    assert_eq!(
        offending(&report, Promise::TransitionIsGuarded),
        vec![(17, String::new())]
    );
}

// ---------------------------------------------------------------------------
// Issue #61: Havoc-only process equivalence reduction (stateful in-tx & locks)
// ---------------------------------------------------------------------------

fn check_with_opts(ir: &Ir, instances: u32, symmetry: bool) -> Report {
    let run_one = |checker: Checker| {
        check::check(
            ir,
            &Options {
                checker,
                instances,
                values: check::DEFAULT_VALUES,
                rows: check::DEFAULT_ROWS,
                symmetry,
                budget: check::Budget::HOUR,
                scope: check::Scope::default(),
                entity_scopes: Default::default(),
                out: None,
            },
        )
        .unwrap_or_else(|e| panic!("{e:?}"))
    };
    let report = run_one(Checker::everystate());
    match Checker::tlc() {
        Ok(tlc) => {
            let reference = run_one(tlc);
            for promise in Promise::ALL {
                assert_eq!(
                    (reference.verdict(promise), offending(&reference, promise)),
                    (report.verdict(promise), offending(&report, promise)),
                    "instances={instances} symmetry={symmetry} {promise}: TLC and everystate disagree"
                );
            }
            let states = |r: &Report| r.entities.iter().map(|e| e.states).collect::<Vec<_>>();
            assert_eq!(
                states(&reference),
                states(&report),
                "instances={instances} symmetry={symmetry}: state counts differ"
            );
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    report
}

fn lock_key(func: &str, line: u32) -> Value {
    json!({
        "op": "lock",
        "kind": "key",
        "key": {"fn": func, "parts": [func]},
        "at": at(line),
    })
}

fn row_lock_key(func: &str, line: u32) -> Value {
    json!({
        "op": "lock",
        "kind": "key",
        "key": {"fn": func, "parts": [{"row": "Doc", "field": "id", "value": "id"}]},
        "at": at(line),
    })
}

fn lock_row(throws: bool, line: u32) -> Value {
    json!({
        "op": "lock",
        "kind": "row",
        "entity": "Doc",
        "row": {"id": "id"},
        "throws": throws,
        "at": at(line),
    })
}

/// Equivalent in-transaction havoc-only processes (READ COMMITTED, SERIALIZABLE,
/// optional throw, unconditional throw, advisory lock, throwing row lock, and
/// outside-tx loop havoc) collapse to O(1) states and processes while reporting
/// every original havoc place with a counterexample ending in its own process,
/// across `instances = 1, 2` and `symmetry = true, false` on everystate and TLC.
#[test]
fn equivalent_stateful_havoc_only_processes_collapse_without_growing_states() {
    type BodyFn = fn(u32) -> Vec<Value>;
    let build = |n: u32, make_body: BodyFn| {
        let mut procs = vec![process("Doc.create", 1, vec![create(2)])];
        for i in 0..n {
            let base = 100 + 20 * i;
            procs.push(process(&format!("Sync.run{i}"), base, make_body(base)));
        }
        ir(&["id"], procs)
    };

    let shapes: [(&str, BodyFn); 7] = [
        ("in-tx-rc", |b| {
            vec![tx(
                "read_committed",
                b + 1,
                vec![json!({"op": "havoc", "entity": "Doc", "at": at(b + 2)})],
            )]
        }),
        ("in-tx-serializable", |b| {
            vec![tx(
                "serializable",
                b + 1,
                vec![json!({"op": "havoc", "entity": "Doc", "at": at(b + 2)})],
            )]
        }),
        ("in-tx-opt-throw", |b| {
            vec![tx(
                "read_committed",
                b + 1,
                vec![
                    json!({"op": "havoc", "entity": "Doc", "at": at(b + 2)}),
                    json!({"op": "if", "cond": "opaque", "at": at(b + 3), "then": [{"op": "throw", "at": at(b + 4)}]}),
                ],
            )]
        }),
        ("in-tx-always-throw", |b| {
            vec![tx(
                "read_committed",
                b + 1,
                vec![
                    json!({"op": "havoc", "entity": "Doc", "at": at(b + 2)}),
                    json!({"op": "throw", "at": at(b + 3)}),
                ],
            )]
        }),
        ("in-tx-adv-lock", |b| {
            vec![tx(
                "read_committed",
                b + 1,
                vec![
                    lock_key("doc_lock", b + 1),
                    json!({"op": "havoc", "entity": "Doc", "at": at(b + 2)}),
                ],
            )]
        }),
        ("in-tx-row-lock-throws", |b| {
            vec![tx(
                "read_committed",
                b + 1,
                vec![
                    lock_row(true, b + 1),
                    json!({"op": "havoc", "entity": "Doc", "at": at(b + 2)}),
                ],
            )]
        }),
        ("outside-tx-loop-havoc", |b| {
            vec![json!({
                "op": "for_each",
                "bind": "item",
                "at": at(b + 1),
                "body": [{"op": "havoc", "entity": "Doc", "at": at(b + 2)}],
            })]
        }),
    ];

    for &(label, make_body) in &shapes {
        let ir2 = build(2, make_body);
        let ir6 = build(6, make_body);
        for instances in [1u32, 2] {
            for symmetry in [false, true] {
                let r2 = check_with_opts(&ir2, instances, symmetry);
                let r6 = check_with_opts(&ir6, instances, symmetry);
                assert_eq!(
                    (r2.entities[0].states, r2.entities[0].processes),
                    (r6.entities[0].states, r6.entities[0].processes),
                    "{label} (instances={instances}, sym={symmetry}): states and processes must stay constant from K=2 to K=6"
                );
                let expected_lines: BTreeSet<u32> = (0..6).map(|i| 102 + 20 * i).collect();
                let got_lines: BTreeSet<u32> = offending(&r6, Promise::TerminalIsFinal)
                    .into_iter()
                    .map(|(l, _)| l)
                    .collect();
                assert_eq!(
                    got_lines, expected_lines,
                    "{label}: every collapsed havoc place must be reported"
                );
                for p in &r6.entities[0].promises {
                    if p.promise != Promise::TerminalIsFinal {
                        continue;
                    }
                    for f in p.per_place() {
                        if let PlaceFinding::Write {
                            at, transitions, ..
                        } = f
                        {
                            for t in transitions {
                                let last = t.trace().last().expect("step").clone();
                                let idx = (at.line - 102) / 20;
                                assert_eq!(
                                    (last.at.line, last.process.as_str()),
                                    (at.line, format!("Sync.run{idx}").as_str()),
                                    "{label}: last trace step must name the original process and line"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Soundness guard: an unlocked in-tx havoc or a havoc holding a DIFFERENT
/// advisory lock key must NOT collapse into one holding `doc_lock`, or a real
/// stale-write violation on a `doc_lock`-guarded writer would vanish (false pass).
#[test]
fn different_lock_key_or_unlocked_havoc_never_collapses_into_locked_havoc() {
    let guarded_writer = process(
        "Doc.close",
        20,
        vec![tx(
            "read_committed",
            21,
            vec![
                lock_key("doc_lock", 22),
                read("doc", "id", 23),
                guard_throw("doc", &["OPEN"], 24),
                write(by_id("id"), json!("any"), "DONE", 26),
            ],
        )],
    );
    let locked_havoc = |name: &str, line: u32, key: &str| {
        process(
            name,
            line,
            vec![tx(
                "read_committed",
                line + 1,
                vec![
                    lock_key(key, line + 2),
                    json!({"op": "havoc", "entity": "Doc", "at": at(line + 3)}),
                ],
            )],
        )
    };

    // Baseline: only `doc_lock` havoc -> `Doc.close` (line 26) is serialized and NOT stale.
    let safe_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            guarded_writer.clone(),
            locked_havoc("Sync.sameA", 40, "doc_lock"),
            locked_havoc("Sync.sameB", 50, "doc_lock"),
        ],
    );
    let safe = check(&safe_ir);
    assert!(
        !offending(&safe, Promise::NoStaleTransition)
            .iter()
            .any(|(l, _)| *l == 26),
        "when all havocs take doc_lock, line 26 must not be stale"
    );
    assert_eq!(safe.entities[0].processes, 3); // create + close + 1 collapsed Sync.sameA

    // Different advisory key (`other_lock`): MUST NOT collapse into `doc_lock`, so line 26 IS stale!
    let diff_key_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            guarded_writer.clone(),
            locked_havoc("Sync.same", 40, "doc_lock"),
            locked_havoc("Sync.other", 60, "other_lock"),
        ],
    );
    let diff_key = check(&diff_key_ir);
    assert!(
        offending(&diff_key, Promise::NoStaleTransition)
            .iter()
            .any(|(l, _)| *l == 26),
        "different lock key must not collapse into doc_lock: line 26 must be stale"
    );
    assert_eq!(diff_key.entities[0].processes, 4);

    // Unlocked in-tx havoc: MUST NOT collapse into `doc_lock`, so line 26 IS stale!
    let unlocked_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            guarded_writer,
            locked_havoc("Sync.same", 40, "doc_lock"),
            process(
                "Sync.unlocked",
                70,
                vec![tx(
                    "read_committed",
                    71,
                    vec![json!({"op": "havoc", "entity": "Doc", "at": at(72)})],
                )],
            ),
        ],
    );
    let unlocked = check(&unlocked_ir);
    assert!(
        offending(&unlocked, Promise::NoStaleTransition)
            .iter()
            .any(|(l, _)| *l == 26),
        "unlocked in-tx havoc must not collapse into doc_lock: line 26 must be stale"
    );
    assert_eq!(unlocked.entities[0].processes, 4);
}

/// Soundness guards for every structural discriminator: different transaction
/// boundary, different isolation level, different rollback/commit capability,
/// different lock order, non-throwing row lock, havoc-before-lock, mixed
/// precise+havoc, and `needs_born` lock differences MUST remain separate.
#[test]
fn non_equivalent_havoc_only_shapes_stay_separate() {
    // 1. Outside-tx vs in-tx RC vs in-tx Serializable vs in-tx opt-throw vs in-tx always-throw:
    //    all 5 are distinct equivalence classes -> 1 create + 5 = 6 processes!
    let distinct_tx_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "H.outside",
                10,
                vec![json!({"op": "havoc", "entity": "Doc", "at": at(11)})],
            ),
            process(
                "H.rc",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![json!({"op": "havoc", "entity": "Doc", "at": at(22)})],
                )],
            ),
            process(
                "H.ser",
                30,
                vec![tx(
                    "serializable",
                    31,
                    vec![json!({"op": "havoc", "entity": "Doc", "at": at(32)})],
                )],
            ),
            process(
                "H.optThrow",
                40,
                vec![tx(
                    "read_committed",
                    41,
                    vec![
                        json!({"op": "havoc", "entity": "Doc", "at": at(42)}),
                        json!({"op": "if", "cond": "opaque", "at": at(43), "then": [{"op": "throw", "at": at(44)}]}),
                    ],
                )],
            ),
            process(
                "H.alwaysThrow",
                50,
                vec![tx(
                    "read_committed",
                    51,
                    vec![
                        json!({"op": "havoc", "entity": "Doc", "at": at(52)}),
                        json!({"op": "throw", "at": at(53)}),
                    ],
                )],
            ),
        ],
    );
    let rep = check_with_opts(&distinct_tx_ir, 1, true);
    assert_eq!(
        rep.entities[0].processes, 6,
        "all 5 distinct havoc-only tx/isolation/rollback shapes must stay separate"
    );

    // 2. Different lock acquisition order: (k1; k2; havoc) vs (k2; k1; havoc) stay separate.
    let lock_order_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Order.ab",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        lock_key("k1", 12),
                        lock_key("k2", 13),
                        json!({"op": "havoc", "entity": "Doc", "at": at(14)}),
                    ],
                )],
            ),
            process(
                "Order.ba",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        lock_key("k2", 22),
                        lock_key("k1", 23),
                        json!({"op": "havoc", "entity": "Doc", "at": at(24)}),
                    ],
                )],
            ),
        ],
    );
    let rep = check_with_opts(&lock_order_ir, 1, true);
    assert_eq!(
        rep.entities[0].processes, 3,
        "different lock orders must not collapse"
    );

    // 3. Conservative mutex guards: non-throwing LockRow (`throws: false`) and
    //    havoc-before-lock (`havoc; LockKey`) are NOT collapsed.
    let conservative_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "NoThrow.a",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        lock_row(false, 12),
                        json!({"op": "havoc", "entity": "Doc", "at": at(13)}),
                    ],
                )],
            ),
            process(
                "NoThrow.b",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        lock_row(false, 22),
                        json!({"op": "havoc", "entity": "Doc", "at": at(23)}),
                    ],
                )],
            ),
            process(
                "HavocFirst.a",
                30,
                vec![tx(
                    "read_committed",
                    31,
                    vec![
                        json!({"op": "havoc", "entity": "Doc", "at": at(32)}),
                        lock_key("k1", 33),
                    ],
                )],
            ),
            process(
                "HavocFirst.b",
                40,
                vec![tx(
                    "read_committed",
                    41,
                    vec![
                        json!({"op": "havoc", "entity": "Doc", "at": at(42)}),
                        lock_key("k1", 43),
                    ],
                )],
            ),
        ],
    );
    let rep = check_with_opts(&conservative_ir, 1, true);
    assert_eq!(
        rep.entities[0].processes, 5,
        "non-throwing LockRow and havoc-before-lock must not collapse"
    );

    // 4. `LockRow(throws=true)` on generated `id` (`needs_born=true`) vs non-generated `code`
    //    (`needs_born=false`): must NOT collapse!
    let born_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "ByGen.a",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        lock_row(true, 12),
                        json!({"op": "havoc", "entity": "Doc", "at": at(13)}),
                    ],
                )],
            ),
            process(
                "ByCode.b",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"code": "code"}, "throws": true, "at": at(22)}),
                        json!({"op": "havoc", "entity": "Doc", "at": at(23)}),
                    ],
                )],
            ),
        ],
    );
    let rep = check_with_opts(&born_ir, 1, true);
    assert_eq!(
        rep.entities[0].processes, 3,
        "needs_born=true LockRow must not collapse with needs_born=false LockRow"
    );

    // 5. Row-parameterized advisory lock key (`parts: [row]`) has an unlocked
    //    specialization (`id != tracked`) that can still havoc the tracked row,
    //    so it does not satisfy `has_common_mutex` and stays conservatively uncollapsed.
    let row_key_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "RowKey.a",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        row_lock_key("doc_lock", 12),
                        json!({"op": "havoc", "entity": "Doc", "at": at(13)}),
                    ],
                )],
            ),
            process(
                "RowKey.b",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![
                        row_lock_key("doc_lock", 22),
                        json!({"op": "havoc", "entity": "Doc", "at": at(23)}),
                    ],
                )],
            ),
        ],
    );
    let rep = check_with_opts(&row_key_ir, 1, true);
    assert_eq!(
        rep.entities[0].processes, 3,
        "row-parameterized advisory key havoc must stay conservatively uncollapsed"
    );

    // 6. Mixed precise + havoc inside tx must NOT collapse with pure in-tx havoc.
    let mixed_ir = ir(
        &["id"],
        vec![
            process("Doc.create", 1, vec![create(2)]),
            process(
                "Mixed.a",
                10,
                vec![tx(
                    "read_committed",
                    11,
                    vec![
                        write(by_id("id"), json!({"in": ["NEW"]}), "OPEN", 12),
                        json!({"op": "havoc", "entity": "Doc", "at": at(13)}),
                    ],
                )],
            ),
            process(
                "Pure.b",
                20,
                vec![tx(
                    "read_committed",
                    21,
                    vec![json!({"op": "havoc", "entity": "Doc", "at": at(22)})],
                )],
            ),
        ],
    );
    let rep = check_with_opts(&mixed_ir, 1, true);
    assert_eq!(
        rep.entities[0].processes, 3,
        "mixed write+havoc must not collapse with pure in-tx havoc"
    );
}

/// Soundness guard: on a two-row user promise (`rows = 2`), stateful in-tx
/// havoc-only processes are NOT collapsed (so independent per-slot row locks
/// are never dropped under `instances = 1`).
#[test]
fn multi_row_model_does_not_collapse_stateful_in_tx_havoc() {
    let ir: Ir = serde_json::from_value(json!({
        "ir": 19,
        "entities": [{
            "name": "Seat",
            "status": {"field": "status", "enum": "SeatStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "FREE",
            "terminal": [],
            "generated": ["id"],
            "states": [
                {"name": "FREE", "at": "prisma/schema.prisma:2:3"},
                {"name": "HELD", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [],
        }],
        "processes": [
            process("Seat.create", 1, vec![json!({"op": "create", "entity": "Seat", "status": {"default": true}, "at": at(2)})]),
            process("Seat.syncA", 10, vec![tx("read_committed", 11, vec![json!({"op": "havoc", "entity": "Seat", "at": at(12)})])]),
            process("Seat.syncB", 20, vec![tx("read_committed", 21, vec![json!({"op": "havoc", "entity": "Seat", "at": at(22)})])]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "at-most-one-held",
            "entity": "Seat",
            "rows": ["a", "b"],
            "at": "anabasis.promises.ts:1:1",
            "holds": {"or": [
                {"cmp": [{"field": "status", "row": "a"}, "!=", "HELD"]},
                {"cmp": [{"field": "status", "row": "b"}, "!=", "HELD"]},
            ]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");
    let report = check::check(
        &ir,
        &Options {
            checker: Checker::everystate(),
            instances: 1,
            values: (-1, 1),
            rows: 2,
            symmetry: true,
            budget: check::Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .expect("check succeeds");
    // All 3 processes stay separate on the 2-row promise (no stateful collapse).
    assert_eq!(report.promises[0].slice.processes, 3);
    assert!(
        !report.promises[0]
            .notes
            .iter()
            .any(|n| n.contains("as another of the same shape")),
        "multi-row promise must not collapse stateful in-tx havocs: {:?}",
        report.promises[0].notes
    );
}
