//! The generator, from hand-written IR: one test per rule of the model that
//! the corpus does not pin down on its own (`docs/model.md`). Each asserts a
//! verdict the rule decides, so a test fails when the rule stops holding.

use anabasis::check::{self, Checker, Finding, Options, Promise, Report, Verdict};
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
        "ir": 2,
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
            for f in &p.findings {
                match f {
                    Finding::Write { at, transitions } => {
                        for t in transitions {
                            out.push((at.line, format!("{} -> {}", t.from, t.to)));
                        }
                    }
                    Finding::Unguarded { at } => out.push((at.line, String::new())),
                    Finding::State { state, .. } => out.push((0, state.clone())),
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
                    "ReadCommitted",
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
                    "ReadCommitted",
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
    let racy = check(&read_then_write("ReadCommitted"));
    assert_eq!(
        offending(&racy, Promise::TerminalIsFinal),
        vec![(25, "VOID -> DONE".into()), (35, "DONE -> VOID".into())],
        "{}",
        check::report::render(&racy)
    );
    let atomic = check(&read_then_write("Serializable"));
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
                    "ReadCommitted",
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
                    "ReadCommitted",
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
                        "Serializable",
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
                "ReadCommitted",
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
                vec![tx("ReadCommitted", 2, vec![create(3)])],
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
                "ReadCommitted",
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
        .and_then(|p| p.findings.first())
        .and_then(|f| match f {
            Finding::Write { transitions, .. } => transitions[0].trace.last().cloned(),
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
                    "ReadCommitted",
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
                "ReadCommitted",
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
                vec![tx("Serializable", 2, vec![create(3)])],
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
        "ir": 2,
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
                    tx("ReadCommitted", 15, vec![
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
