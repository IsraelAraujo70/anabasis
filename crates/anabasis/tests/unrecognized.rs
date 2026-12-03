//! Risk 1: a pattern the extractor does not understand must never vanish.
//!
//! `tests/fixtures/unrecognized` is a small backend made of such patterns,
//! each touching Order. Every line marked `// uncovered: any` must be listed
//! in `uncovered` and carry an operation that can set any status (`havoc`, a
//! write to `unknown`, a create of `unknown`); every line marked
//! `// uncovered: only` must be listed in `uncovered`. No other line may be.
//! `tests/fixtures/unrecognized-values` does the same for values of a
//! numeric field a promise names: every line marked `// uncovered: value`
//! must be listed and carry an operation that sets the field to any value.
//! `tests/fixtures/unrecognized-times` does the same for times: a comparison
//! of times the model does not follow (`only`) and an instant written into a
//! lease's field that is not the clock or null (`value`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anabasis::ir::{CreateStatus, Op, To, Update, Val};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Any,
    Only,
    Value,
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized")
}

/// Numeric values the extractor cannot evaluate.
fn values_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized-values")
}

/// Times a lease's model does not follow: same markers, another project.
fn times_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized-times")
}

/// A `Date` changed in place: every time is any time.
fn date_setters_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/date-setters")
}

/// A lease on an `@updatedAt` field: every write stamps it.
fn updated_at_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/updated-at")
}

/// Statuses and ids overwritten in memory: same markers, another project.
fn memory_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/memory-writes")
}

/// Lists handed to project code that reads, changes or keeps them, in a
/// project that writes no status in memory (#36).
fn escape_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/escape")
}

/// Inputs narrowed by a `case` or a `===` (#123), in a project that hands
/// `this` to no code that may write any field.
fn narrowing_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/narrowing")
}

/// NestJS DI patterns that must stay havoc + uncovered: over-budget providers,
/// cyclic `useExisting`, opaque `useFactory`, non-trivial `useValue`, and
/// missing function-typed custom `@Inject` tokens (#66).
fn di_budget_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized-di-budget")
}

/// Dynamic NestJS modules and external-calling `useFactory` providers (#66).
fn di_dynamic_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized-di-dynamic")
}

/// Callback patterns that must stay havoc + uncovered: external entry-point
/// callbacks, escaping closures, mutated callback arrays, `this`-reading
/// options callbacks, reassigned callback fields, escaped spreads, and
/// over-budget callbacks (#66).
fn callbacks_unrecognized_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized-callbacks")
}

/// Dynamic-property, `Object.assign(this, ...)`, `Object.defineProperty`,
/// `Reflect.set`, and subclass field taint scenarios (#73).
fn delegates_unrecognized_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized-delegates")
}

/// Write-shape precision soundness negatives: unmodeled conditional spreads,
/// unsafe casts / OR / opaque `where` filters, and unawaited DB or async-throw
/// helpers (#100).
fn write_shapes_unrecognized_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unrecognized-write-shapes")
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
                    "value" => Expect::Value,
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
                to: Some(To::Unknown),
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

/// Where the IR sets a numeric field to any value.
fn any_value_ops(ops: &[Op], out: &mut BTreeSet<(String, u32)>) {
    for op in ops {
        match op {
            Op::Create { set, at, .. } if set.values().any(Val::is_unknown) => {
                out.insert((at.file.clone(), at.line));
            }
            Op::Write { set, at, .. }
                if set
                    .values()
                    .any(|u| matches!(u, Update::Set(v) if v.is_unknown())) =>
            {
                out.insert((at.file.clone(), at.line));
            }
            Op::If {
                then, otherwise, ..
            } => {
                any_value_ops(then, out);
                any_value_ops(otherwise, out);
            }
            Op::ForEach { body, .. } | Op::Transaction { body, .. } => any_value_ops(body, out),
            _ => {}
        }
    }
}

#[test]
fn every_pattern_the_extractor_does_not_understand_is_reported() {
    check_uncovered(&fixture(), 98);
    check_uncovered(&memory_fixture(), 5);
    check_uncovered(&narrowing_fixture(), 13);
    check_uncovered(&values_fixture(), 9);
    check_uncovered(&times_fixture(), 13);
    check_uncovered(&date_setters_fixture(), 2);
    check_uncovered(&di_budget_fixture(), 6);
    check_uncovered(&di_dynamic_fixture(), 2);
    check_uncovered(&callbacks_unrecognized_fixture(), 9);
    check_uncovered(&delegates_unrecognized_fixture(), 18);
    check_uncovered(&write_shapes_unrecognized_fixture(), 26);
}

/// Issue #73: every entry point in `DelegateClosureController` that performs a
/// write through a stored delegate or a transaction-escaping closure must emit
/// a `havoc` operation (never an empty process body).
#[test]
fn delegate_in_object_property_and_tx_closure_emit_havoc() {
    let ir = anabasis::extract(&fixture()).unwrap_or_else(|e| panic!("{e:?}"));
    let expected = [
        "DelegateClosureController.boxDirect",
        "DelegateClosureController.boxAmbient",
        "DelegateClosureController.arrDirect",
        "DelegateClosureController.fieldDirect",
        "DelegateClosureController.outerLetTx",
        "DelegateClosureController.boxAlias",
        "DelegateClosureController.boxHelper",
        "DelegateClosureController.boxLogical",
        "DelegateClosureController.boxDestructure",
        "DelegateClosureController.boxForOf",
        "DelegateClosureController.boxSpread",
        "DelegateClosureController.crossFieldRead",
        "DelegateClosureController.sharedBoxRead",
        "DelegateClosureController.preCapturedLet",
        "DelegateClosureController.closureDirect",
        "DelegateClosureController.closureAmbient",
        "DelegateClosureController.closureOuterLetDirect",
        "DelegateClosureController.closureOuterLetAmbient",
        "DelegateClosureController.closureBoxDirect",
        "DelegateClosureController.closureTxDirect",
        "DelegateClosureController.boxAfterRollback",
        "DelegateClosureController.hookBeforeBoxWrite",
        "DelegateClosureController.nullProtoAlias",
        "DelegateClosureController.mergedSharedBoxRead",
        "DelegateClosureController.arrayDestructuredBox",
        "DelegateClosureController.forOfSharedBoxRead",
        "DelegateClosureController.holderClosure",
        "DelegateClosureController.voidStashBox",
        "DelegateClosureController.ctorHolder",
        "DelegateClosureController.computedDestructure",
        "DelegateClosureController.numericAndDynamicMember",
        "DelegateClosureController.importedBoxRead",
        "DelegateClosureController.objectAssignBox",
        "DelegateClosureController.overwrittenReaderRun",
        "DelegateClosureController.logicalLhsReturn",
        "DelegateClosureController.accessorWrites",
        "DelegateClosureController.fieldBoxRead",
        "DelegateClosureController.mapRead",
        "DelegateClosureController.wrapRead",
        "DelegateClosureController.tryFinallyBox",
        "DelegateClosureController.tryAndWhileSetter",
        "DelegateClosureController.getterVariants",
        "DelegateClosureController.newVariants",
        "DelegateClosureController.spreadAndComputedMutable",
        "DelegateClosureController.coalesceInst",
    ];
    for id in expected {
        let process = ir
            .processes
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing process {id}"));
        let mut ops = BTreeSet::new();
        any_status_ops(&process.body, &mut ops);
        assert!(
            !ops.is_empty(),
            "process {id} vanished silently (no havoc/any-status op in body): {:#?}",
            process.body
        );
    }
    // Factory-returned object method reading `this.d` must extract its real write (#73 R2 #6b).
    let factory_proc = ir
        .processes
        .iter()
        .find(|p| p.id == "DelegateClosureController.factoryObjMethod")
        .expect("missing DelegateClosureController.factoryObjMethod");
    assert!(
        !factory_proc.body.is_empty(),
        "factoryObjMethod vanished silently"
    );
}

fn check_uncovered(root: &Path, at_least: usize) {
    let markers = markers(root);
    assert!(
        markers.len() >= at_least,
        "{}: the fixture lost markers: {}",
        root.display(),
        markers.len()
    );

    let ir = anabasis::extract(root).unwrap_or_else(|e| panic!("{e:?}"));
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
    let mut any_value = BTreeSet::new();
    for process in &ir.processes {
        any_status_ops(&process.body, &mut any);
        any_value_ops(&process.body, &mut any_value);
    }
    let modeled_as_nothing: Vec<_> = markers
        .iter()
        .filter(|(at, expect)| match expect {
            Expect::Any => !any.contains(*at),
            Expect::Value => !any_value.contains(*at),
            Expect::Only => false,
        })
        .map(|(at, _)| at)
        .collect();
    assert!(
        modeled_as_nothing.is_empty(),
        "listed as uncovered but missing its any-status (or any-value) operation in the IR: {modeled_as_nothing:?}"
    );
}

/// `(file, line)` and the expectation of every `// expect: ...` marker:
/// `none` (no operation at that line) or a JSON object the operation at that
/// line must contain.
fn expectations(root: &Path) -> BTreeMap<(String, u32), Option<serde_json::Value>> {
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
                let Some((_, expect)) = line.split_once("// expect: ") else {
                    continue;
                };
                let expect = match expect.trim() {
                    "none" => None,
                    json => Some(
                        serde_json::from_str(json)
                            .unwrap_or_else(|e| panic!("{rel}:{}: {e}", i + 1)),
                    ),
                };
                out.insert((rel.clone(), i as u32 + 1), expect);
            }
        }
    }
    out
}

fn ops_by_line(ops: &[Op], out: &mut BTreeMap<(String, u32), Vec<serde_json::Value>>) {
    for op in ops {
        let json = serde_json::to_value(op).expect("json");
        let at: anabasis::ir::Loc = serde_json::from_value(json["at"].clone()).expect("at");
        out.entry((at.file.clone(), at.line))
            .or_default()
            .push(json);
        match op {
            Op::If {
                then, otherwise, ..
            } => {
                ops_by_line(then, out);
                ops_by_line(otherwise, out);
            }
            Op::ForEach { body, .. } | Op::Transaction { body, .. } | Op::Block { body, .. } => {
                ops_by_line(body, out)
            }
            _ => {}
        }
    }
}

/// Where the code allows more than a pattern looks like at first sight, the
/// IR must not model less: no guard that may be skipped, no filter stronger
/// than the one that runs, no write lost to aliasing.
#[test]
fn guards_filters_and_rows_are_never_stronger_than_the_code() {
    check_expectations(&fixture(), 14);
    check_expectations(&memory_fixture(), 4);
    check_expectations(&escape_fixture(), 24);
    check_expectations(&narrowing_fixture(), 5);
    check_expectations(&values_fixture(), 7);
    check_expectations(&times_fixture(), 5);
    check_expectations(&updated_at_fixture(), 4);
    check_expectations(&write_shapes_unrecognized_fixture(), 11);
}

fn check_expectations(root: &Path, at_least: usize) {
    let expectations = expectations(root);
    assert!(
        expectations.len() >= at_least,
        "the fixture lost markers: {}",
        expectations.len()
    );
    let ir = anabasis::extract(root).unwrap_or_else(|e| panic!("{e:?}"));
    let mut by_line = BTreeMap::new();
    for process in &ir.processes {
        ops_by_line(&process.body, &mut by_line);
    }
    let mut failures = Vec::new();
    for (at, expect) in &expectations {
        let found = by_line.get(at).cloned().unwrap_or_default();
        match expect {
            None if !found.is_empty() => {
                failures.push(format!("{at:?}: expected no operation, got {found:?}"))
            }
            None => {}
            Some(want) => {
                let want = want.as_object().expect("an object");
                let hit = found
                    .iter()
                    .any(|op| want.iter().all(|(k, v)| op.get(k) == Some(v)));
                if !hit {
                    failures.push(format!(
                        "{at:?}: expected an operation with {want:?}, got {found:?}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
