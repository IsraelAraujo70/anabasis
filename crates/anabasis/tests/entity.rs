//! `check --entity`: only the named entities are checked, the others are
//! listed as not selected, and the exit code speaks of the checked ones.
//! Each test works on a copy of `fixtures/two-entities` with its planted bug
//! (an unguarded `send` on Invoice).

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::{BIN, TempDir, UNGUARDED_SEND, copy_fixture, edit, entities, names, verdict};
use serde_json::Value;

fn buggy(name: &str) -> TempDir {
    let dir = TempDir::new(&format!("entity-{name}"));
    copy_fixture("two-entities", &dir.0);
    let (file, from, to) = UNGUARDED_SEND;
    edit(&dir.0.join(file), from, to);
    dir
}

fn check(project: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("check")
        .args(args)
        .arg(project)
        .output()
        .expect("the binary runs")
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "not JSON ({e}): {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn checks_only_the_named_entity() {
    common::require_everystate();
    let dir = buggy("named");
    let out = check(&dir.0, &["--entity", "Invoice", "--format", "json"]);
    let report = json(&out);
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert_eq!(entities(&report), ["Invoice"]);
    assert_eq!(names(&report["not_selected"]), ["Order"]);
    assert_eq!(verdict(&report, "Invoice", "terminal-is-final"), "violated");
}

#[test]
fn a_violation_in_an_entity_left_out_does_not_fail_the_check() {
    common::require_everystate();
    let dir = buggy("left-out");
    let out = check(&dir.0, &["--entity", "Order", "--format", "json"]);
    let report = json(&out);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert_eq!(entities(&report), ["Order"]);
    assert_eq!(names(&report["not_selected"]), ["Invoice"]);
}

#[test]
fn the_text_report_names_what_was_left_out() {
    common::require_everystate();
    let dir = buggy("text");
    let out = check(&dir.0, &["--entity", "Order"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("Not selected with --entity, not checked: Invoice"),
        "{text}"
    );
}

#[test]
fn an_unknown_entity_is_an_error() {
    let dir = buggy("unknown");
    let out = check(&dir.0, &["--entity", "Refund"]);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    let err = err
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" │ ", " ");
    assert!(
        err.contains("--entity Refund: not an entity anabasis checks in this project (it checks: Invoice, Order)"),
        "{err}"
    );
}

#[test]
fn sarif_needs_every_entity() {
    let dir = buggy("sarif");
    let out = check(&dir.0, &["--entity", "Order", "--format", "sarif"]);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("with --entity, the entities not checked"),
        "{err}"
    );
}

#[test]
fn entity_and_changed_do_not_combine() {
    let dir = buggy("changed");
    let out = check(&dir.0, &["--entity", "Order", "--changed", "HEAD"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn baseline_entries_about_entities_left_out_are_not_stale() {
    common::require_everystate();
    let dir = buggy("baseline");
    std::fs::write(
        dir.0.join("anabasis.baseline.toml"),
        "baseline = 1\n\n[[finding]]\npromise = \"transition-is-guarded\"\nentity = \"Invoice\"\nfile = \"src/invoices.controller.ts\"\nfunction = \"InvoicesController.send\"\nreason = \"accepted\"\n",
    )
    .expect("the baseline is written");
    let out = check(&dir.0, &["--entity", "Order", "--format", "json"]);
    let report = json(&out);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert_eq!(names(&report["not_selected"]), ["Invoice"]);
    assert!(report["baseline"].is_object(), "{report}");
    let stale = report["baseline"]["stale"].as_array().map_or(0, Vec::len);
    assert_eq!(stale, 0, "{report}");
}

#[test]
fn entity_and_update_baseline_do_not_combine() {
    let dir = buggy("update");
    let out = check(&dir.0, &["--entity", "Order", "--update-baseline"]);
    assert_eq!(out.status.code(), Some(2));
}
