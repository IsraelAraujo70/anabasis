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
        "ir": 2,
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
    check::slices(ir, check::DEFAULT_INSTANCES)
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
