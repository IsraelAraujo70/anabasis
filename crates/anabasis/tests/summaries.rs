//! Write summaries (#125): `void this.service.method()` stands for what the
//! method may write, at the call. `tests/fixtures/void-summary` marks each
//! `void` with `// case: <name>`; this test says what the IR must hold
//! there and whether the line is listed as not covered.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anabasis::ir::Op;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/void-summary")
}

/// `name -> (file, line)` of every `// case: name` marker.
fn cases(root: &Path) -> BTreeMap<String, (String, u32)> {
    let mut out = BTreeMap::new();
    for entry in fs::read_dir(root.join("src")).expect("fixture dir") {
        let path = entry.expect("entry").path();
        let rel = format!("src/{}", path.file_name().unwrap().to_string_lossy());
        let text = fs::read_to_string(&path).expect("source");
        for (i, line) in text.lines().enumerate() {
            if let Some((_, name)) = line.split_once("// case: ") {
                out.insert(name.trim().to_owned(), (rel.clone(), i as u32 + 1));
            }
        }
    }
    out
}

/// A havoc of an entity: of every field (`None`), or of these.
type Havoc = (String, Option<Vec<String>>);

fn havocs(ops: &[Op], out: &mut BTreeMap<(String, u32), BTreeSet<Havoc>>) {
    for op in ops {
        match op {
            Op::Havoc {
                entity, fields, at, ..
            } => {
                out.entry((at.file.clone(), at.line))
                    .or_default()
                    .insert((entity.clone(), fields.clone()));
            }
            Op::If {
                then, otherwise, ..
            } => {
                havocs(then, out);
                havocs(otherwise, out);
            }
            Op::ForEach { body, .. } | Op::Transaction { body, .. } | Op::Block { body, .. } => {
                havocs(body, out)
            }
            _ => {}
        }
    }
}

fn of(entity: &str, fields: Option<&[&str]>) -> Havoc {
    (
        entity.to_owned(),
        fields.map(|f| f.iter().map(|s| s.to_string()).collect()),
    )
}

#[test]
fn a_void_call_is_the_write_summary_of_its_method() {
    let root = fixture();
    let ir = anabasis::extract(&root).unwrap_or_else(|e| panic!("{e:?}"));
    let mut found = BTreeMap::new();
    for p in &ir.processes {
        havocs(&p.body, &mut found);
    }
    let uncovered: BTreeSet<(String, u32)> = ir
        .uncovered
        .iter()
        .map(|u| (u.at.file.clone(), u.at.line))
        .collect();
    let every = || BTreeSet::from([of("Acct", None), of("Card", None)]);
    // What each `void` is, and whether it is listed: a summary that names a
    // tracked field leaves its timing to "not covered".
    let want: Vec<(&str, BTreeSet<Havoc>, bool)> = vec![
        // The tracked field it sets, on rows that exist.
        ("field", BTreeSet::from([of("Acct", Some(&["bal"]))]), true),
        // Writes of an untracked model and an untracked field: nothing.
        ("untracked", BTreeSet::new(), false),
        // A create: anything on that entity, and nothing on the others.
        ("create", BTreeSet::from([of("Acct", None)]), true),
        (
            "other-entity",
            BTreeSet::from([of("Card", Some(&["status"]))]),
            true,
        ),
        // It starts itself again with `void`: the least stable summary.
        (
            "recursion",
            BTreeSet::from([of("Acct", Some(&["status"]))]),
            true,
        ),
        // Two methods that start each other: each may write what the other
        // does, also the one computed second (its summary is not kept
        // from the pass that saw the first one still empty).
        (
            "cycle-a",
            BTreeSet::from([of("Acct", Some(&["bal", "status"]))]),
            true,
        ),
        (
            "cycle-b",
            BTreeSet::from([of("Acct", Some(&["bal", "status"]))]),
            true,
        ),
        // A receiver chosen at run time (`a ? x : y`) between two services
        // the code names: the union of both summaries (#66), never one
        // alternative's writes alone.
        (
            "one-of",
            BTreeSet::from([of("Acct", Some(&["bal", "status"]))]),
            true,
        ),
        // A function whose `.bind` fixes a service that writes, a class with a static
        // method that writes: arguments the database is reached through.
        ("bound", every(), true),
        ("class", every(), true),
        // A local table of handlers picked by an argument: with the
        // argument any value, any handler may run (one that reaches the
        // database is code the extractor does not follow there).
        ("computed-key", every(), true),
        // Review round 2: an object holding a function, an instance built
        // with `new` (an arrow field), anything but plain data, is no
        // argument a summary stands for; a class picked from a table by an
        // argument is code the summary loses track of: every entity.
        ("nested", every(), true),
        ("arrow-field", every(), true),
        ("class-table", every(), true),
        // A callback handed in and passed on to a library (`setTimeout`).
        ("library-callback", every(), true),
        // A callback that reaches the database, a `void` inside a
        // transaction, a closure: what a `void` was before, every entity.
        ("callback", every(), true),
        ("in-transaction", every(), true),
        ("closure", every(), true),
    ];
    let cases = cases(&root);
    let mut failures = Vec::new();
    for (name, havocs, listed) in want {
        let at = cases
            .get(name)
            .unwrap_or_else(|| panic!("no `// case: {name}`"));
        let got = found.get(at).cloned().unwrap_or_default();
        if got != havocs {
            failures.push(format!("{name} {at:?}: want {havocs:?}, got {got:?}"));
        }
        if uncovered.contains(at) != listed {
            failures.push(format!("{name} {at:?}: listed {}, want {listed}", !listed));
        }
    }
    assert!(
        failures.is_empty(),
        "\n{}\nuncovered: {:#?}",
        failures.join("\n"),
        ir.uncovered
    );
}
