//! `anabasis conform` on traces the corpus scenarios recorded on a real
//! Postgres (`tests/fixtures/traces`, with the repository's path written
//! `{repo}`), without a database: every trace conforms to the model of its
//! own twin, and traces that leave the model (the buggy twin's run against
//! the fixed twin's model, a trace broken on purpose, a model with a
//! transition dropped) do not.
//!
//! To record the traces again after changing the corpus: run the scenarios
//! (`corpus/README.md`) and copy `corpus/traces/<case>/<variant>.jsonl` here,
//! with the repository's absolute path replaced by `{repo}`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use anabasis::conform::{self, Report};
use common::TempDir;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository")
}

fn project(case: &str, variant: &str) -> PathBuf {
    repo().join("corpus/cases").join(case).join(variant)
}

/// The recorded trace of `case/variant`, as the scenario wrote it.
fn trace(case: &str, variant: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/traces")
        .join(case)
        .join(format!("{variant}.jsonl"));
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("{repo}", &repo().to_string_lossy())
}

/// `anabasis conform` on `project` with the trace `text`.
fn run(project: &Path, text: &str) -> Report {
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = TempDir::new(&format!("conform-{n}"));
    let file = dir.0.join("trace.jsonl");
    fs::write(&file, text).expect("write the trace");
    anabasis::conform_project(project, &file, None).unwrap_or_else(|e| panic!("{e:?}"))
}

const CASES: [&str; 11] = [
    "01-payment-late-failure",
    "02-order-ship-cancel",
    "03-account-lock-keys",
    "04-booking-awaiting-payment",
    "05-shipment-transition-table",
    "06-ticket-raw-autoclose",
    "07-subscription-pause",
    "08-stock-oversell",
    "09-wallet-close-deposit",
    "35-job-step-history",
    "40-job-lease",
];

#[test]
fn every_corpus_trace_conforms_to_the_model_of_its_twin() {
    for case in CASES {
        for variant in ["buggy", "fixed"] {
            let report = run(&project(case, variant), &trace(case, variant));
            let text = conform::render(&report);
            assert!(report.conforms(), "{case}/{variant}:\n{text}");
            assert!(report.failed.is_empty(), "{case}/{variant}:\n{text}");
            if case.starts_with("06") {
                // The cron closes tickets with one raw `UPDATE` and returns
                // a count: no query names a row, and the report says so.
                assert!(report.rows.is_empty(), "{case}/{variant}:\n{text}");
                assert_eq!(report.unchecked.len(), 1, "{case}/{variant}:\n{text}");
            } else if case.starts_with("07") && variant == "buggy" {
                // The bug: `pause` writes only `pausedAt`, which no model
                // tracks, and the cron only reads. Nothing to check.
                assert!(
                    report.rows.iter().all(|r| r.steps == 0),
                    "{case}/{variant}:\n{text}"
                );
                assert_eq!(report.ignored.len(), 4, "{case}/{variant}:\n{text}");
            } else {
                assert!(
                    !report.rows.is_empty() && report.rows.iter().all(|r| r.steps > 0),
                    "{case}/{variant}: every model must check steps\n{text}"
                );
                assert!(report.unchecked.is_empty(), "{case}/{variant}:\n{text}");
            }
        }
    }
}

#[test]
fn bounds_are_widened_to_fit_the_trace_and_said() {
    // Case 09 deposits 5 into the wallet `close` then closes: the promise
    // about status and balance is checked with values up to 5.
    let report = run(
        &project("09-wallet-close-deposit", "buggy"),
        &trace("09-wallet-close-deposit", "buggy"),
    );
    let row = report
        .rows
        .iter()
        .find(|r| r.model == "Wallet: closed-wallet-is-empty")
        .expect("the promise's model");
    assert_eq!(row.values, Some((-2, 5)));
    assert_eq!(row.widened, ["values -2..5 (check uses -2..2)"]);
    assert!(conform::render(&report).contains("bounds widened to fit the trace: values -2..5"));
}

/// The buggy twin's trace, at the fixed twin's paths: the run of the buggy
/// code, read against the fixed code's IR.
fn buggy_against_fixed(case: &str) -> Report {
    run(
        &project(case, "fixed"),
        &trace(case, "buggy").replace("/buggy/", "/fixed/"),
    )
}

#[test]
fn a_buggy_run_leaves_the_model_of_the_fixed_twin_at_the_step_that_differs() {
    // Case 01: the late `payment.failed` turns a refunded payment into
    // FAILED; the fixed twin's filter cannot match a REFUNDED payment.
    let report = buggy_against_fixed("01-payment-late-failure");
    let leaves = report.rows[0].leaves.as_ref().expect("does not conform");
    assert_eq!(leaves.step, 5);
    assert_eq!(leaves.line, 5);
    assert_eq!(leaves.run, "ProviderWebhookController.handle #1");
    assert_eq!(
        leaves.at,
        "src/payments/provider-webhook.controller.ts:35:15"
    );
    assert!(
        leaves.code.ends_with("hit, status FAILED"),
        "{}",
        leaves.code
    );
    assert!(
        leaves
            .allowed
            .iter()
            .any(|a| a
                .starts_with("write at src/payments/provider-webhook.controller.ts:35:15, miss")),
        "{:?}",
        leaves.allowed
    );
    assert!(!report.conforms());

    // Case 07: the buggy `pause` writes no status, the fixed one writes
    // PAUSED, so the buggy write is a miss in the fixed model.
    let report = buggy_against_fixed("07-subscription-pause");
    let leaves = report.rows[0].leaves.as_ref().expect("does not conform");
    assert_eq!(leaves.run, "SubscriptionsController.pause #1");
    assert_eq!(
        leaves.via,
        ["src/subscriptions/subscriptions.controller.ts:15:12"]
    );
    assert!(!report.conforms());
}

#[test]
fn a_buggy_run_whose_statements_the_fixed_twin_moved_is_outside_its_ir() {
    // The fix adds or changes lines: the buggy run's writes match no
    // statement of the fixed IR, and that is not dropped.
    for case in [
        "02-order-ship-cancel",
        "03-account-lock-keys",
        "05-shipment-transition-table",
        "06-ticket-raw-autoclose",
        "08-stock-oversell",
        "09-wallet-close-deposit",
        "40-job-lease",
    ] {
        let report = buggy_against_fixed(case);
        assert!(
            !report.outside.is_empty(),
            "{case}:\n{}",
            conform::render(&report)
        );
        assert!(!report.conforms(), "{case}");
    }
    // Case 04's buggy run is also a run of the fixed model: the webhook's
    // write misses, which any write may do (filters the IR drops).
    assert!(buggy_against_fixed("04-booking-awaiting-payment").conforms());
}

/// The lines of a trace, `edit`ed.
fn edited(text: &str, edit: impl FnOnce(&mut Vec<String>)) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    edit(&mut lines);
    lines.join("\n") + "\n"
}

#[test]
fn a_trace_broken_on_purpose_does_not_conform() {
    let case = "02-order-ship-cancel";
    let buggy = trace(case, "buggy");
    // Lines of the buggy trace: 1 ship reads PAID, 2 cancel reads PAID, 3
    // cancel writes CANCELLED, 4 commit, 5 ship writes SHIPPED, 6 commit.
    assert!(run(&project(case, "buggy"), &buggy).conforms());

    // A value changed: the code says ship wrote DELIVERED.
    let changed = edited(&buggy, |l| {
        l[4] = l[4].replace("\"status\":\"SHIPPED\"", "\"status\":\"DELIVERED\"")
    });
    let report = run(&project(case, "buggy"), &changed);
    let leaves = report.rows[0].leaves.as_ref().expect("a changed value");
    assert_eq!((leaves.step, leaves.line), (4, 5));
    assert!(leaves.code.ends_with("status DELIVERED"), "{}", leaves.code);
    assert!(
        leaves
            .allowed
            .iter()
            .any(|a| a.ends_with("hit, status SHIPPED")),
        "{:?}",
        leaves.allowed
    );

    // A step dropped: cancel writes without the read its run starts with.
    let dropped = edited(&buggy, |l| {
        l.remove(1);
    });
    let report = run(&project(case, "buggy"), &dropped);
    let leaves = report.rows[0].leaves.as_ref().expect("a dropped step");
    assert_eq!(leaves.run, "OrdersController.cancel #1");
    assert!(
        leaves.allowed.iter().all(|a| a.starts_with("read")),
        "{:?}",
        leaves.allowed
    );

    // Two steps swapped: on the fixed twin, cancel's `FOR UPDATE` before
    // ship's write, while ship holds the row lock.
    let fixed = trace(case, "fixed");
    // 1 ship locks, 2 ship reads, 3 ship writes, 4 cancel locks, 5 commit,
    // 6 cancel reads SHIPPED, 7 rollback.
    assert!(run(&project(case, "fixed"), &fixed).conforms());
    let swapped = edited(&fixed, |l| l.swap(2, 3));
    let report = run(&project(case, "fixed"), &swapped);
    let leaves = report.rows[0].leaves.as_ref().expect("swapped steps");
    assert_eq!(leaves.run, "OrdersController.cancel #1");
    assert!(leaves.code.starts_with("row lock"), "{}", leaves.code);
    assert!(
        leaves.allowed.is_empty(),
        "cancel waits on the lock: {:?}",
        leaves.allowed
    );
}

#[test]
fn a_model_with_a_transition_dropped_fails_conformance() {
    let case = "02-order-ship-cancel";
    let root = project(case, "buggy").canonicalize().expect("the project");
    let ir_text = fs::read_to_string(root.join("expected-ir.json")).expect("the IR");
    let events = conform::trace::parse(&trace(case, "buggy")).expect("the trace");
    let opts = conform::Options {
        database: &anabasis::adapter::postgres::POSTGRES,
        everystate: std::env::var_os("ANABASIS_EVERYSTATE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "everystate".into()),
        instances: 2,
        values: (-2, 2),
        out: None,
    };
    let ir = serde_json::from_str(&ir_text).expect("an IR");
    assert!(
        conform::conform(&ir, &root, &events, &opts)
            .expect("conform")
            .conforms()
    );

    // `cancel` loses its write to CANCELLED: the real write is outside.
    let write = r#"{ "op": "write", "entity": "Order", "row": {"id": "id"}, "where": "any", "to": "CANCELLED",
              "on_no_match": "throw", "at": "src/orders/orders.service.ts:32:14",
              "via": ["src/orders/orders.controller.ts:25:12"] }"#;
    assert_eq!(ir_text.matches(write).count(), 1);
    let without = ir_text
        .replace(&format!(",\n            {write}"), "")
        .replace(write, "");
    let ir = serde_json::from_str(&without).expect("an IR");
    let report = conform::conform(&ir, &root, &events, &opts).expect("conform");
    assert!(!report.conforms());
    assert_eq!(report.outside.len(), 1, "{}", conform::render(&report));
    assert_eq!(
        report.outside[0].at.as_deref(),
        Some("src/orders/orders.service.ts:32:23")
    );

    // `ship` writes DELIVERED in the IR: the model cannot write SHIPPED.
    let wrong = ir_text.replace(r#""to": "SHIPPED""#, r#""to": "DELIVERED""#);
    let ir = serde_json::from_str(&wrong).expect("an IR");
    let report = conform::conform(&ir, &root, &events, &opts).expect("conform");
    let leaves = report.rows[0].leaves.as_ref().expect("a wrong transition");
    assert_eq!(leaves.at, "src/orders/orders.service.ts:21:14");
}

#[test]
fn a_query_outside_every_run_is_not_dropped() {
    let case = "09-wallet-close-deposit";
    let text = edited(&trace(case, "buggy"), |l| {
        // The deposit, with no run.
        l[2] = l[2].replacen("\"run\":3", "\"run\":null", 1);
    });
    let report = run(&project(case, "buggy"), &text);
    assert!(!report.conforms());
    assert!(
        report
            .outside
            .iter()
            .any(|o| o.why.contains("outside any traceRun")),
        "{}",
        conform::render(&report)
    );
}

#[test]
fn a_failure_the_model_does_not_show_leaves_the_run() {
    // Ship's write fails with a serialization error: its transaction is
    // left out (the run stopped before it), and the rest still conforms.
    let case = "02-order-ship-cancel";
    let text = edited(&trace(case, "buggy"), |l| {
        let mut e: serde_json::Value = serde_json::from_str(&l[4]).expect("JSON");
        e.as_object_mut().expect("an object").remove("result");
        e["error"] = serde_json::json!({ "name": "PrismaClientKnownRequestError", "code": "P2034", "message": "write conflict" });
        l[4] = e.to_string();
        l[5] = l[5].replace("\"ev\":\"commit\"", "\"ev\":\"rollback\"");
    });
    let report = run(&project(case, "buggy"), &text);
    assert_eq!(report.failed, ["trace line 1", "trace line 5"]);
    assert!(report.conforms(), "{}", conform::render(&report));
}
