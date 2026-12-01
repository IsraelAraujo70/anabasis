//! Locks on a parent row (#36): `FOR UPDATE` of a row of a model that is no
//! entity, by a foreign key read from an entity's row, is a lock on a key the
//! model keeps, and every run that locks the same row's parent that way
//! waits for the others. The model may only keep it when that key is one
//! parent row for good: a required foreign key nothing changes. Each line of
//! `tests/fixtures/parent-locks` marked `// lock: parent`, `none` or
//! `unknown` says what the IR must hold there.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anabasis::ir::{Key, KeyPart, Lock, Op};

fn locks(ops: &[Op], out: &mut BTreeMap<u32, String>) {
    for op in ops {
        match op {
            Op::Lock {
                lock: Lock::Key { key },
                at,
                ..
            } => {
                let kind = match key {
                    Key::Unknown => "unknown",
                    Key::Known { parts, .. } => match parts.as_slice() {
                        [KeyPart::Text(t), KeyPart::Row { .. }]
                            if anabasis::ir::parse_parent_lock(t).is_some() =>
                        {
                            "parent"
                        }
                        _ => "other",
                    },
                };
                out.insert(at.line, kind.into());
            }
            Op::Lock { at, .. } => {
                out.insert(at.line, "row".into());
            }
            Op::If {
                then, otherwise, ..
            } => {
                locks(then, out);
                locks(otherwise, out);
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } => locks(body, out),
            _ => {}
        }
    }
}

#[test]
fn only_a_lock_on_one_parent_for_good_is_kept() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/parent-locks");
    let ir = anabasis::extract(&dir).unwrap_or_else(|e| panic!("{e:?}"));
    let mut got = BTreeMap::new();
    for process in &ir.processes {
        locks(&process.body, &mut got);
    }
    let text = fs::read_to_string(dir.join("src/folders.controller.ts")).expect("source");
    let mut want = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        if let Some((_, mark)) = line.split_once("// lock: ")
            && mark.trim() != "none"
        {
            want.insert(i as u32 + 1, mark.trim().to_owned());
        }
    }
    assert_eq!(want.len(), 7, "the fixture lost markers");
    assert_eq!(got, want);
}

/// With `relationMode = "prisma"` the database has no foreign keys: a
/// required relation does not prove the parent row exists, and a lock on it
/// may lock nothing. No parent lock is kept there.
#[test]
fn no_parent_lock_without_foreign_keys_in_the_database() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/parent-locks-emulated");
    let ir = anabasis::extract(&dir).unwrap_or_else(|e| panic!("{e:?}"));
    let mut got = BTreeMap::new();
    for process in &ir.processes {
        locks(&process.body, &mut got);
    }
    assert!(got.values().all(|k| k != "parent"), "{got:?}");
}
