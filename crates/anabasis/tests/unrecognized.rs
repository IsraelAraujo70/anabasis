//! Risk 1: a pattern the extractor does not understand must never vanish.
//!
//! `tests/fixtures/unrecognized` is a small backend made of such patterns,
//! each touching Order. Every line marked `// uncovered: any` must be listed
//! in `uncovered` and carry an operation that can set any status (`havoc`, a
//! write to `unknown`, a create of `unknown`); every line marked
//! `// uncovered: only` must be listed in `uncovered`. No other line may be.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anabasis::ir::{CreateStatus, Op, To};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Any,
    Only,
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized")
}

/// `(file, line)` of every marker in the fixture's sources.
fn markers(root: &Path) -> BTreeMap<(String, u32), Expect> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.join("src")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("fixture dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .expect("inside fixture")
                .to_string_lossy()
                .replace('\\', "/");
            let text = fs::read_to_string(&path).expect("source");
            for (i, line) in text.lines().enumerate() {
                let Some((_, marker)) = line.split_once("// uncovered: ") else {
                    continue;
                };
                let expect = match marker.trim() {
                    "any" => Expect::Any,
                    "only" => Expect::Only,
                    other => panic!("{rel}:{}: unknown marker `{other}`", i + 1),
                };
                out.insert((rel.clone(), i as u32 + 1), expect);
            }
        }
    }
    out
}

/// Where the IR has an operation that can set any status.
fn any_status_ops(ops: &[Op], out: &mut BTreeSet<(String, u32)>) {
    for op in ops {
        match op {
            Op::Havoc { at, .. }
            | Op::Write {
                to: To::Unknown,
                at,
                ..
            }
            | Op::Create {
                status: CreateStatus::Unknown,
                at,
                ..
            } => {
                out.insert((at.file.clone(), at.line));
            }
            Op::If {
                then, otherwise, ..
            } => {
                any_status_ops(then, out);
                any_status_ops(otherwise, out);
            }
            Op::ForEach { body, .. } | Op::Transaction { body, .. } => any_status_ops(body, out),
            _ => {}
        }
    }
}

#[test]
fn every_pattern_the_extractor_does_not_understand_is_reported() {
    let root = fixture();
    let markers = markers(&root);
    assert!(
        markers.len() >= 18,
        "the fixture lost markers: {}",
        markers.len()
    );

    let ir = anabasis::extract(&root).unwrap_or_else(|e| panic!("{e:?}"));
    let uncovered: BTreeSet<(String, u32)> = ir
        .uncovered
        .iter()
        .map(|u| (u.at.file.clone(), u.at.line))
        .collect();
    let marked: BTreeSet<(String, u32)> = markers.keys().cloned().collect();
    let missing: Vec<_> = marked.difference(&uncovered).collect();
    let extra: Vec<_> = uncovered.difference(&marked).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "swallowed (marked, not in uncovered): {missing:?}\nunexpected uncovered: {extra:?}\nuncovered: {:#?}",
        ir.uncovered
    );

    let mut any = BTreeSet::new();
    for process in &ir.processes {
        any_status_ops(&process.body, &mut any);
    }
    let modeled_as_nothing: Vec<_> = markers
        .iter()
        .filter(|(at, expect)| **expect == Expect::Any && !any.contains(*at))
        .map(|(at, _)| at)
        .collect();
    assert!(
        modeled_as_nothing.is_empty(),
        "listed as uncovered but missing its any-status operation in the IR: {modeled_as_nothing:?}"
    );
}
