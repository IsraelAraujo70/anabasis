//! Tests for `[project].exclude` monorepo / harness boundary filtering.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project, edit};
use serde_json::Value;

fn case_213_fixed() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases/213-order-ambient-context-wrapper/fixed")
}

fn add_file(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
    fs::write(&full, text).unwrap_or_else(|e| panic!("{path}: {e}"));
}

fn has_op(v: &Value, op: &str) -> bool {
    match v {
        Value::Object(o) => {
            o.get("op").and_then(Value::as_str) == Some(op)
                || o.values().any(|child| has_op(child, op))
        }
        Value::Array(items) => items.iter().any(|child| has_op(child, op)),
        _ => false,
    }
}

#[test]
fn project_exclude_ignores_sibling_app_and_test_harnesses_and_notes_in_report() {
    let dir = TempDir::new("project-exclude-clean");
    copy_project(&case_213_fixed(), &dir.0);

    // Add an unrelated sibling app leaking `TxContext.getStore()` and a test
    // harness that directly constructs `OrdersService` (poisoning DI and
    // ambient store soundness before exclusion).
    add_file(
        &dir.0,
        "apps/admin-api/src/admin-tool.ts",
        "import { TxContext } from '../../../src/database/tx-context.js';\nexport function leakStore() { return TxContext.getStore(); }\n",
    );
    add_file(
        &dir.0,
        "src/orders/orders.harness.ts",
        "import { OrdersService } from './orders.service.js';\nexport function makeTestService(db: any, orders: any, notifier: any) { return new OrdersService(db, orders, notifier); }\n",
    );

    // Without `[project].exclude`, extraction fails closed on `OrdersController.pay`.
    let ir_before: Value =
        serde_json::to_value(anabasis::extract(&dir.0).expect("extract before")).unwrap();
    let pay_before = ir_before["processes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "OrdersController.pay")
        .unwrap();
    assert!(
        has_op(pay_before, "havoc"),
        "expected havoc before excluding sibling app and harness"
    );

    // Configure `[project].exclude`.
    edit(
        &dir.0.join("anabasis.toml"),
        "[transactions]",
        "[project]\nexclude = [\"apps/admin-api/**\", \"**/*.harness.ts\"]\n\n[transactions]",
    );

    let ir_after: Value =
        serde_json::to_value(anabasis::extract(&dir.0).expect("extract after")).unwrap();
    assert!(
        ir_after["uncovered"].as_array().unwrap().is_empty(),
        "unexpected uncovered after exclude: {:#?}",
        ir_after["uncovered"]
    );
    let pay_after = ir_after["processes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "OrdersController.pay")
        .unwrap();
    assert!(has_op(pay_after, "transaction"));
    assert!(!has_op(pay_after, "havoc"));

    // Check report must explicitly disclose `[project].exclude` in `notes`.
    let report = anabasis::check_entities(
        &dir.0,
        anabasis::check::Checker::Everystate,
        None,
        &["Order".to_owned()],
    )
    .expect("check_entities");
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("[project].exclude") && n.contains("apps/admin-api/**")),
        "expected [project].exclude disclosure note in report.notes, got: {:?}",
        report.notes
    );
}

#[test]
fn project_exclude_fails_closed_when_included_code_imports_excluded_helper() {
    let dir = TempDir::new("project-exclude-imported-fails-closed");
    copy_project(&case_213_fixed(), &dir.0);

    add_file(
        &dir.0,
        "src/excluded/helper.ts",
        "export async function mutateOrder(db: any, id: string) {\n  await db.order.update({ where: { id }, data: { status: 'SHIPPED' } });\n}\n",
    );
    edit(
        &dir.0.join("src/orders/orders.service.ts"),
        "import { ConflictException, Injectable } from '@nestjs/common';",
        "import { ConflictException, Injectable } from '@nestjs/common';\nimport { mutateOrder } from '../excluded/helper.js';",
    );
    edit(
        &dir.0.join("src/orders/orders.service.ts"),
        "      const { count } = await this.orders.markPaid(id, tx);",
        "      await mutateOrder(this.db, id);\n      const { count } = await this.orders.markPaid(id, tx);",
    );
    edit(
        &dir.0.join("anabasis.toml"),
        "[transactions]",
        "[project]\nexclude = [\"src/excluded/**\"]\n\n[transactions]",
    );

    let ir: Value = serde_json::to_value(anabasis::extract(&dir.0).expect("extract")).unwrap();
    let pay = ir["processes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "OrdersController.pay")
        .unwrap();
    assert!(
        has_op(pay, "havoc"),
        "passing DB access into an excluded file must fail closed with havoc"
    );
}

#[test]
fn project_exclude_rejects_typos_and_invalid_patterns() {
    let cases = [
        (
            "unmatched-typo",
            r#"["apps/does-not-exist/**"]"#,
            "matches no source file",
        ),
        ("empty-pattern", r#"[""]"#, "empty pattern"),
        ("leading-slash", r#"["/src/**"]"#, "relative path"),
        ("parent-dir", r#"["../outside/**"]"#, ".."),
        ("backslash", r#"["src\\**"]"#, "/"),
        (
            "duplicate",
            r#"["src/common/**", "src/common/**"]"#,
            "duplicate",
        ),
    ];

    for (name, exclude_toml, expected_substr) in cases {
        let dir = TempDir::new(&format!("project-exclude-err-{name}"));
        copy_project(&case_213_fixed(), &dir.0);
        edit(
            &dir.0.join("anabasis.toml"),
            "[transactions]",
            &format!("[project]\nexclude = {exclude_toml}\n\n[transactions]"),
        );
        let err =
            anabasis::extract(&dir.0).expect_err(&format!("{name}: expected config/project error"));
        let msg = format!("{err}");
        assert!(
            msg.contains(expected_substr),
            "{name}: expected error containing {expected_substr:?}, got: {msg}"
        );
    }
}
