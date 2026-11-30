//! An entity's slice holds everything its check reads; `watch` and
//! `check --changed` skip the entity while the slice stays equal. So a change
//! to something the check reads must change the slice, and a change to
//! anything else should not (or every save would check everything).

use anabasis::check::{self, Slice};
use anabasis::ir::Ir;
use serde_json::{Value, json};

fn at(line: u32) -> String {
    format!("src/app.ts:{line}:1")
}

/// Two entities, `Doc` and `Tag`, each OPEN or DONE.
fn ir(processes: Vec<Value>) -> Ir {
    let entity = |name: &str, line: u32| {
        json!({
            "name": name,
            "status": {"field": "status", "enum": format!("{name}Status"), "at": format!("prisma/schema.prisma:{line}:3")},
            "default": "OPEN",
            "terminal": ["DONE"],
            "generated": [],
            "states": [
                {"name": "OPEN", "at": format!("prisma/schema.prisma:{}:3", line + 1)},
                {"name": "DONE", "at": format!("prisma/schema.prisma:{}:3", line + 2)},
            ],
        })
    };
    let value = json!({
        "ir": 3,
        "entities": [entity("Doc", 1), entity("Tag", 10)],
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

fn write(entity: &str, to: &str, line: u32) -> Value {
    json!({"op": "write", "entity": entity, "row": {"id": "id"}, "where": "any", "to": to,
           "on_no_match": "noop", "at": at(line)})
}

fn lock(key: &str, line: u32) -> Value {
    json!({"op": "lock", "kind": "advisory",
           "key": {"fn": "pg_advisory_xact_lock", "parts": [key]}, "at": at(line)})
}

fn tx(line: u32, body: Vec<Value>) -> Value {
    json!({"op": "transaction", "isolation": "ReadCommitted", "at": at(line), "body": body})
}

fn slice(ir: &Ir, entity: &str) -> Slice {
    check::slices(ir, check::DEFAULT_INSTANCES, check::DEFAULT_VALUES)
        .into_iter()
        .find(|s| s.entity().name == entity)
        .unwrap_or_else(|| panic!("no slice for {entity}"))
}

#[test]
fn a_change_to_another_entity_leaves_the_slice_equal() {
    let before = ir(vec![
        process("close_doc", 1, vec![write("Doc", "DONE", 2)]),
        process("close_tag", 5, vec![write("Tag", "DONE", 6)]),
    ]);
    let after = ir(vec![
        process("close_doc", 1, vec![write("Doc", "DONE", 2)]),
        process("close_tag", 5, vec![write("Tag", "OPEN", 6)]),
    ]);
    assert_eq!(slice(&before, "Doc"), slice(&after, "Doc"));
    assert_ne!(slice(&before, "Tag"), slice(&after, "Tag"));
}

/// A lock with a constant key may block every writer that takes it, so the
/// process holding it is part of every entity's model, even one it never
/// touches: changing its key can change what happens to `Doc`.
#[test]
fn a_process_holding_a_constant_lock_is_in_every_slice() {
    let with_key = |key: &str| {
        ir(vec![
            process(
                "close_doc",
                1,
                vec![tx(2, vec![lock("global", 3), write("Doc", "DONE", 4)])],
            ),
            process(
                "close_tag",
                10,
                vec![tx(11, vec![lock(key, 12), write("Tag", "DONE", 13)])],
            ),
        ])
    };
    assert_ne!(
        slice(&with_key("global"), "Doc"),
        slice(&with_key("other"), "Doc")
    );
}

#[test]
fn a_change_to_the_entity_changes_the_slice() {
    let before = ir(vec![process("close_doc", 1, vec![write("Doc", "DONE", 2)])]);
    let after = ir(vec![process("close_doc", 1, vec![write("Doc", "OPEN", 2)])]);
    assert_ne!(slice(&before, "Doc"), slice(&after, "Doc"));
}

// User promises (M4): each has a slice of its own.

/// `Doc` with an `Int` field `pages`, the promises given, and processes that
/// write its status or its pages.
fn with_promises(promises: Vec<Value>, processes: Vec<Value>) -> Ir {
    let mut value = serde_json::to_value(ir(processes)).expect("IR to JSON");
    value["entities"][0]["fields"] = json!([{"name": "pages", "at": "prisma/schema.prisma:4:3"}]);
    value["promises"] = json!(promises);
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn pages_floor(floor: i64) -> Value {
    json!({"name": "pages-floor", "entity": "Doc", "at": "anabasis.promises.ts:3:1",
           "holds": {"cmp": [{"field": "pages"}, ">=", floor]}})
}

fn add_pages(n: i64, line: u32) -> Value {
    json!({"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
           "set": {"pages": {"add": n}}, "on_no_match": "noop", "at": at(line)})
}

fn slice_of(ir: &Ir, key: &str, values: (i64, i64)) -> Slice {
    check::slices(ir, check::DEFAULT_INSTANCES, values)
        .into_iter()
        .find(|s| s.key() == key)
        .unwrap_or_else(|| panic!("no slice {key}"))
}

/// Editing only a promise changes its slice, and no other: `watch` and
/// `--changed` check it again, and only it.
#[test]
fn a_promise_is_in_its_slice() {
    let processes = || {
        vec![
            process("close_doc", 1, vec![write("Doc", "DONE", 2)]),
            process("add_pages", 5, vec![add_pages(1, 6)]),
        ]
    };
    let before = with_promises(vec![pages_floor(0)], processes());
    let after = with_promises(vec![pages_floor(1)], processes());
    let v = check::DEFAULT_VALUES;
    assert_ne!(
        slice_of(&before, "Doc: pages-floor", v),
        slice_of(&after, "Doc: pages-floor", v)
    );
    assert_eq!(slice_of(&before, "Doc", v), slice_of(&after, "Doc", v));
}

/// The range of values is part of a promise's model, and of no built-in one.
#[test]
fn the_value_range_is_in_a_promises_slice() {
    let ir = with_promises(
        vec![pages_floor(0)],
        vec![process("add_pages", 5, vec![add_pages(1, 6)])],
    );
    assert_ne!(
        slice_of(&ir, "Doc: pages-floor", (-2, 2)),
        slice_of(&ir, "Doc: pages-floor", (-3, 3))
    );
    assert_eq!(slice_of(&ir, "Doc", (-2, 2)), slice_of(&ir, "Doc", (-3, 3)));
}

/// The backward slice: a process that writes no field a promise names (here,
/// it reads the row and writes only its status) is not in the promise's
/// model, so a change to it checks nothing again.
#[test]
fn a_process_that_writes_nothing_a_promise_names_is_not_in_its_slice() {
    let ir_with = |to: &str| {
        let read = json!({"op": "read", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                          "bind": "doc", "on_no_match": "throw", "at": at(2)});
        with_promises(
            vec![pages_floor(0)],
            vec![
                process("close_doc", 1, vec![read, write("Doc", to, 3)]),
                process("add_pages", 5, vec![add_pages(1, 6)]),
            ],
        )
    };
    let v = check::DEFAULT_VALUES;
    let slice = slice_of(&ir_with("DONE"), "Doc: pages-floor", v);
    let ids: Vec<&str> = slice.processes().iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["add_pages"]);
    assert_eq!(slice, slice_of(&ir_with("OPEN"), "Doc: pages-floor", v));
}
