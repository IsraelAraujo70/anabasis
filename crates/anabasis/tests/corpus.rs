//! Acceptance for M1: on every corpus project, the extracted IR is exactly the
//! hand-written `expected-ir.json`, and what it lists as not covered is what
//! `expected.toml` lists.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use anabasis::ir::{Ir, Op};
use anabasis_corpus::{Project, Promise, Verdict, cases_dir, load};
use serde_json::Value;

fn corpus() -> Vec<Project> {
    load(&cases_dir()).unwrap_or_else(|e| panic!("{e}"))
}

fn expected_ir(project: &Project) -> Value {
    let path = project.dir.join("expected-ir.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn extracted(project: &Project) -> Ir {
    anabasis::extract(&project.dir).unwrap_or_else(|e| panic!("{}: {e:?}", project.id()))
}

fn diff(expected: &Value, actual: &Value) -> String {
    let expected = serde_json::to_string_pretty(expected).expect("json");
    let actual = serde_json::to_string_pretty(actual).expect("json");
    similar::TextDiff::from_lines(&expected, &actual)
        .unified_diff()
        .context_radius(4)
        .header("expected-ir.json", "extracted")
        .to_string()
}

#[test]
fn the_extracted_ir_of_every_corpus_project_is_the_hand_written_one() {
    let mut failures = Vec::new();
    for project in corpus() {
        let expected = expected_ir(&project);
        let actual = serde_json::to_value(extracted(&project)).expect("the IR serializes");
        if actual != expected {
            failures.push(format!("{}\n{}", project.id(), diff(&expected, &actual)));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn what_is_not_covered_is_what_expected_toml_lists() {
    for project in corpus() {
        let ir = extracted(&project);
        let got: BTreeSet<(PathBuf, usize)> = ir
            .uncovered
            .iter()
            .map(|u| (PathBuf::from(&u.at.file), u.at.line as usize))
            .collect();
        let want: BTreeSet<(PathBuf, usize)> = project
            .expected
            .uncovered
            .iter()
            .map(|u| (u.file.clone(), u.line))
            .collect();
        assert_eq!(got, want, "{}: uncovered", project.id());
    }
}

#[test]
fn hand_written_irs_are_valid_ir_and_round_trip() {
    for project in corpus() {
        let expected = expected_ir(&project);
        let ir: Ir = serde_json::from_value(expected.clone())
            .unwrap_or_else(|e| panic!("{}: expected-ir.json is not IR: {e}", project.id()));
        let again = serde_json::to_value(&ir).expect("json");
        assert_eq!(
            again,
            expected,
            "{}: expected-ir.json does not round-trip",
            project.id()
        );
    }
}

/// The two oracles describe the same code: every write a counterexample may
/// end at (per `expected.toml`) is a write in the expected IR, and every
/// status `no-dead-state` names is a state of an entity.
#[test]
fn expected_toml_and_expected_ir_agree() {
    for project in corpus() {
        let ir: Ir = serde_json::from_value(expected_ir(&project)).expect("valid IR");
        let mut writes = BTreeSet::new();
        for process in &ir.processes {
            collect_writes(&process.body, &mut writes);
        }
        for (promise, expectation) in &project.expected.promises {
            if expectation.verdict != Verdict::Violated {
                continue;
            }
            for at in &expectation.at {
                if *promise == Promise::NoDeadState {
                    let state = at.state.as_deref().expect("no-dead-state names a state");
                    let known = ir
                        .entities
                        .iter()
                        .any(|e| e.states.iter().any(|s| s.name == state));
                    assert!(
                        known,
                        "{} {promise}: {state} is not a state in the IR",
                        project.id()
                    );
                } else {
                    let key = (at.file.to_string_lossy().into_owned(), at.line as u32);
                    assert!(
                        writes.contains(&key),
                        "{} {promise}: no write in expected-ir.json at {}:{}",
                        project.id(),
                        key.0,
                        key.1
                    );
                }
            }
        }
    }
}

fn collect_writes(ops: &[Op], out: &mut BTreeSet<(String, u32)>) {
    for op in ops {
        match op {
            Op::Write { at, .. } | Op::Havoc { at, .. } => {
                out.insert((at.file.clone(), at.line));
            }
            Op::If {
                then, otherwise, ..
            } => {
                collect_writes(then, out);
                collect_writes(otherwise, out);
            }
            Op::ForEach { body, .. } | Op::Transaction { body, .. } => collect_writes(body, out),
            _ => {}
        }
    }
}

#[test]
fn the_cli_prints_the_ir_and_one_diagram_per_entity() {
    let project = corpus()
        .into_iter()
        .find(|p| p.id() == "02-order-ship-cancel/buggy")
        .expect("case 02 exists");
    let bin = env!("CARGO_BIN_EXE_anabasis");
    let out = std::process::Command::new(bin)
        .args(["extract".as_ref(), project.dir.as_os_str()])
        .output()
        .expect("the binary runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(printed, expected_ir(&project));

    let out = std::process::Command::new(bin)
        .args([
            "extract".as_ref(),
            project.dir.as_os_str(),
            "--format".as_ref(),
            "mermaid".as_ref(),
        ])
        .output()
        .expect("the binary runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).expect("utf-8");
    assert_eq!(text.matches("stateDiagram-v2").count(), 1, "{text}");
    for edge in [
        "[*] --> PENDING: OrdersController.create",
        "PENDING --> PAID: WebhooksController.payment",
        "PAID --> SHIPPED: OrdersController.ship",
        "PENDING --> CANCELLED: OrdersController.cancel",
        "PAID --> CANCELLED: OrdersController.cancel",
        "SHIPPED --> DELIVERED: WebhooksController.carrier",
        "DELIVERED --> [*]",
    ] {
        assert!(text.contains(edge), "missing `{edge}` in\n{text}");
    }
}

/// The examples in `docs/ir.md` are corpus files, verbatim.
#[test]
fn the_examples_in_docs_ir_md_are_the_expected_irs() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let doc = fs::read_to_string(root.join("docs/ir.md")).expect("docs/ir.md");
    let mut examples = 0;
    let mut rest = doc.as_str();
    while let Some(start) = rest.find("<!-- expected-ir: ") {
        let after = &rest[start + "<!-- expected-ir: ".len()..];
        let (path, after) = after.split_once(" -->").expect("closed marker");
        let block = after
            .split_once("```json\n")
            .and_then(|(_, b)| b.split_once("\n```"))
            .map(|(json, _)| json)
            .expect("a json block after the marker");
        let shown: Value = serde_json::from_str(block).unwrap_or_else(|e| panic!("{path}: {e}"));
        let file = fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
        let file: Value = serde_json::from_str(&file).expect("json");
        assert_eq!(shown, file, "docs/ir.md shows a different {path}");
        examples += 1;
        rest = after;
    }
    assert_eq!(
        examples, 2,
        "docs/ir.md should show the IR of two corpus projects"
    );
}
