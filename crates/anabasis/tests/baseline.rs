//! The baseline of known findings (#47): `anabasis.baseline.toml` lists the
//! findings a project accepts for now. `check` exits 0 when every finding is
//! in it and 1 on any other, and the report marks each finding `known` or
//! `new`. A finding is named without its line (promise, entity, file, the
//! function that holds the write, and the transition), so moving code does
//! not make an accepted finding new. `check --update-baseline` rewrites the
//! file from the findings of a full check, keeping each kept entry's `reason`.
//!
//! Each test copies a buggy corpus twin and edits the copy; the corpus itself
//! carries no baseline, so `check` on a twin still exits 1.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{BIN, TempDir, copy_project, edit};
use serde_json::Value;

const BASELINE: &str = "anabasis.baseline.toml";

/// A copy of the corpus twin `case/variant` in a fresh directory, without
/// `node_modules` or the generated Prisma client.
fn twin(test: &str, case: &str, variant: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new(&format!("baseline-{test}"));
    let from = anabasis_corpus::cases_dir().join(case).join(variant);
    let to = dir.0.join("app");
    copy_project(&from, &to);
    (dir, to)
}

fn anabasis(project: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("check")
        .arg(project)
        .args(args)
        .output()
        .expect("the binary runs")
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("an exit code")
}

/// `check --update-baseline`, which must succeed and write the file.
fn update(project: &Path) -> toml::Table {
    let out = anabasis(project, &["--update-baseline"]);
    assert_eq!(
        code(&out),
        0,
        "--update-baseline exits 0\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    read_baseline(project)
}

fn read_baseline(project: &Path) -> toml::Table {
    let path = project.join(BASELINE);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.parse()
        .unwrap_or_else(|e| panic!("{}: not TOML: {e}", path.display()))
}

/// `check --format json`: the report and the exit code (0 or 1).
fn report(project: &Path, extra: &[&str]) -> (Value, i32) {
    let mut args = vec!["--format", "json"];
    args.extend_from_slice(extra);
    let out = anabasis(project, &args);
    let code = code(&out);
    assert!(
        code == 0 || code == 1,
        "exit {code}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    (json, code)
}

/// A finding as the baseline names it, rendered on one line for asserts:
/// `promise entity file function [transition | state kind]`.
fn key(entry: &toml::Value) -> String {
    let field = |name: &str| entry.get(name).and_then(toml::Value::as_str);
    let mut parts = vec![
        field("promise").expect("promise"),
        field("entity").expect("entity"),
    ];
    match field("state") {
        Some(state) => {
            parts.push(state);
            parts.push(field("dead").expect("dead"));
        }
        None => {
            parts.push(field("file").expect("file"));
            parts.push(field("function").expect("function"));
            parts.extend(field("transition"));
        }
    }
    parts.join(" ")
}

fn entries(baseline: &toml::Table) -> Vec<String> {
    let mut keys: Vec<String> = baseline
        .get("finding")
        .and_then(toml::Value::as_array)
        .map(|a| a.iter().map(key).collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

/// Every finding of a JSON report with its mark (`known` or `new`), as
/// `promise entity file:line [transition | state] mark`.
fn marks(report: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for entity in report["entities"].as_array().expect("entities") {
        let name = entity["entity"].as_str().expect("an entity");
        for promise in entity["promises"].as_array().expect("promises") {
            let p = promise["promise"].as_str().expect("a promise");
            for finding in promise["findings"].as_array().into_iter().flatten() {
                match finding["kind"].as_str().expect("a kind") {
                    "write" => {
                        let at = finding["at"].as_str().expect("at");
                        for t in finding["transitions"].as_array().expect("transitions") {
                            out.push(format!(
                                "{p} {name} {at} {} -> {} {}",
                                t["from"].as_str().expect("from"),
                                t["to"].as_str().expect("to"),
                                t["baseline"].as_str().expect("a mark on the transition"),
                            ));
                        }
                    }
                    "havoc" => {
                        let transitions = finding["transitions"].as_array().expect("transitions");
                        for place in finding["places"].as_array().expect("places") {
                            let at = place["at"].as_str().expect("at");
                            let marks = place["baseline"]
                                .as_array()
                                .expect("marks on the havoc place");
                            assert_eq!(marks.len(), transitions.len());
                            for (t, m) in transitions.iter().zip(marks) {
                                out.push(format!(
                                    "{p} {name} {at} {} -> {} {}",
                                    t["from"].as_str().expect("from"),
                                    t["to"].as_str().expect("to"),
                                    m.as_str().expect("a mark on the transition"),
                                ));
                            }
                        }
                    }
                    "state" => out.push(format!(
                        "{p} {name} {} {}",
                        finding["state"].as_str().expect("state"),
                        finding["baseline"].as_str().expect("a mark"),
                    )),
                    _ => out.push(format!(
                        "{p} {name} {} {}",
                        finding["at"].as_str().expect("at"),
                        finding["baseline"].as_str().expect("a mark"),
                    )),
                }
            }
        }
    }
    for promise in report["promises"].as_array().into_iter().flatten() {
        let p = promise["promise"].as_str().expect("a promise");
        let name = promise["entity"].as_str().expect("an entity");
        for finding in promise["findings"].as_array().into_iter().flatten() {
            if let Some(places) = finding.get("places").and_then(Value::as_array) {
                for place in places {
                    out.push(format!(
                        "promise/{p} {name} {} {}",
                        place["at"].as_str().expect("at"),
                        place["baseline"].as_str().expect("a mark"),
                    ));
                }
            } else {
                out.push(format!(
                    "promise/{p} {name} {} {}",
                    finding["at"].as_str().expect("at"),
                    finding["baseline"].as_str().expect("a mark"),
                ));
            }
        }
    }
    out.sort();
    out
}

fn new(report: &Value) -> Vec<String> {
    marks(report)
        .into_iter()
        .filter(|m| m.ends_with(" new"))
        .collect()
}

fn stale(report: &Value) -> Vec<String> {
    let mut keys: Vec<String> = report["baseline"]["stale"]
        .as_array()
        .expect("baseline.stale")
        .iter()
        .map(|e| key(&serde_json::from_value(e.clone()).expect("an entry")))
        .collect();
    keys.sort();
    keys
}

const SERVICE: &str = "src/orders/orders.service.ts";

fn sarif_schema() -> jsonschema::Validator {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sarif-schema-2.1.0.json");
    let schema: Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("the SARIF schema")).expect("JSON");
    jsonschema::draft4::new(&schema).expect("the schema compiles")
}
const WEBHOOKS: &str = "src/webhooks/webhooks.controller.ts";

/// The findings of `02-order-ship-cancel/buggy`, as `expected.toml` lists
/// them, named the baseline's way.
const ORDER_FINDINGS: [&str; 9] = [
    "no-stale-transition Order src/orders/orders.service.ts OrdersService.cancel DELIVERED -> CANCELLED",
    "no-stale-transition Order src/orders/orders.service.ts OrdersService.cancel SHIPPED -> CANCELLED",
    "no-stale-transition Order src/orders/orders.service.ts OrdersService.ship CANCELLED -> SHIPPED",
    "no-stale-transition Order src/orders/orders.service.ts OrdersService.ship DELIVERED -> SHIPPED",
    "terminal-is-final Order src/orders/orders.service.ts OrdersService.cancel DELIVERED -> CANCELLED",
    "terminal-is-final Order src/orders/orders.service.ts OrdersService.ship CANCELLED -> SHIPPED",
    "terminal-is-final Order src/orders/orders.service.ts OrdersService.ship DELIVERED -> SHIPPED",
    "transition-is-guarded Order src/orders/orders.service.ts OrdersService.cancel",
    "transition-is-guarded Order src/orders/orders.service.ts OrdersService.ship",
];

/// The gate this feature relaxes is real: without a baseline the buggy twin
/// fails, and the report carries no baseline section and no marks.
#[test]
fn without_a_baseline_a_buggy_twin_exits_1() {
    let (_dir, app) = twin("none", "02-order-ship-cancel", "buggy");
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 1);
    assert!(json.get("baseline").is_none(), "{json}");
    assert!(!app.join(BASELINE).exists());
}

/// `--update-baseline` writes every finding, named without lines, and then
/// `check` exits 0 and marks every finding known, with everystate and TLC.
#[test]
fn a_baseline_with_every_finding_exits_0() {
    let (_dir, app) = twin("all-known", "02-order-ship-cancel", "buggy");
    let baseline = update(&app);
    assert_eq!(
        baseline.get("baseline").and_then(toml::Value::as_integer),
        Some(1)
    );
    assert_eq!(entries(&baseline), ORDER_FINDINGS);
    let text = fs::read_to_string(app.join(BASELINE)).expect("the baseline");
    assert!(
        text.lines()
            .all(|l| !l.starts_with("line") && !l.starts_with("column") && !l.contains(".ts:")),
        "no line numbers in the baseline:\n{text}"
    );

    let (json, code) = report(&app, &[]);
    assert_eq!(code, 0, "{json}");
    assert_eq!(new(&json), Vec::<String>::new());
    assert_eq!(json["baseline"]["file"], BASELINE);
    assert_eq!(
        json["baseline"]["known"], 9,
        "one per offending transition or write"
    );
    assert_eq!(json["baseline"]["new"], 0);
    assert_eq!(stale(&json), Vec::<String>::new());
    // The verdict is still the model's: a known violation is a violation.
    assert_eq!(
        common::verdict(&json, "Order", "terminal-is-final"),
        "violated"
    );

    let text = String::from_utf8(anabasis(&app, &[]).stdout).expect("UTF-8");
    assert!(
        text.contains("known"),
        "the text report says which findings are known:\n{text}"
    );

    if std::env::var_os("ANABASIS_TLC_JAR").is_some() {
        let (tlc, code) = report(&app, &["--checker", "tlc"]);
        assert_eq!(code, 0, "TLC agrees: {tlc}");
        assert_eq!(marks(&tlc), marks(&json));
    }
}

/// Lines move, the finding stays known: code inserted above both writes.
#[test]
fn moving_code_keeps_findings_known() {
    let (_dir, app) = twin("moved", "02-order-ship-cancel", "buggy");
    update(&app);
    edit(
        &app.join(SERVICE),
        "  /** Hands a paid order to the carrier. */",
        "  // Three lines\n  // above both\n  // writes.\n  /** Hands a paid order to the carrier. */",
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 0, "{json}");
    assert_eq!(new(&json), Vec::<String>::new());
    assert!(
        marks(&json)
            .iter()
            .any(|m| m.contains(&format!("{SERVICE}:24:"))),
        "the ship write moved from line 21 to 24: {:?}",
        marks(&json)
    );
}

/// A violation the baseline does not hold fails the check, and only it is
/// new: the carrier webhook loses its status filter.
#[test]
fn a_new_violation_exits_1() {
    let (_dir, app) = twin("new", "02-order-ship-cancel", "buggy");
    update(&app);
    edit(
        &app.join(WEBHOOKS),
        "where: { id: event.orderId, status: OrderStatus.SHIPPED },",
        "where: { id: event.orderId },",
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 1, "{json}");
    let fresh = new(&json);
    assert!(!fresh.is_empty());
    assert!(
        fresh.iter().all(|m| m.contains(WEBHOOKS)),
        "only the carrier write is new: {fresh:?}"
    );
    assert!(
        fresh
            .iter()
            .any(|m| m.starts_with("transition-is-guarded ")),
        "{fresh:?}"
    );
    assert!(
        fresh
            .iter()
            .any(|m| m.starts_with("terminal-is-final ") && m.contains("CANCELLED -> DELIVERED")),
        "{fresh:?}"
    );
    assert_eq!(json["baseline"]["new"], fresh.len());
    assert_eq!(json["baseline"]["known"], 9);
    let text = String::from_utf8(anabasis(&app, &[]).stdout).expect("UTF-8");
    assert!(text.contains("new"), "{text}");
}

/// The transition is part of the name: accepting `CANCELLED -> SHIPPED` at a
/// write does not accept `DELIVERED -> SHIPPED` at the same write.
#[test]
fn each_transition_is_accepted_on_its_own() {
    let (_dir, app) = twin("transition", "02-order-ship-cancel", "buggy");
    update(&app);
    let path = app.join(BASELINE);
    let mut baseline = read_baseline(&app);
    let findings = baseline["finding"].as_array_mut().expect("findings");
    let before = findings.len();
    findings.retain(|e| {
        key(e) != "terminal-is-final Order src/orders/orders.service.ts OrdersService.ship DELIVERED -> SHIPPED"
    });
    assert_eq!(findings.len(), before - 1);
    fs::write(&path, toml::to_string(&baseline).expect("TOML")).expect("write");

    let (json, code) = report(&app, &[]);
    assert_eq!(code, 1);
    let fresh = new(&json);
    assert_eq!(fresh.len(), 1, "{fresh:?}");
    assert!(fresh[0].starts_with("terminal-is-final Order src/orders/orders.service.ts:21:"));
    assert!(fresh[0].ends_with("DELIVERED -> SHIPPED new"));
}

/// Entries count: one entry accepts one finding. A second write with the
/// same name, in the same function, is new.
#[test]
fn a_second_write_with_the_same_name_is_new() {
    let (_dir, app) = twin("twice", "02-order-ship-cancel", "buggy");
    update(&app);
    edit(
        &app.join(SERVICE),
        "      return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
        "      await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n      return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 1, "{json}");
    let fresh = new(&json);
    assert!(!fresh.is_empty());
    assert!(fresh.iter().all(|m| m.contains(SERVICE)), "{fresh:?}");
}

/// Renaming the function that holds a write renames its findings: the old
/// entries are reported as no longer found and the findings are new.
#[test]
fn a_renamed_function_is_new_and_its_entries_stale() {
    let (_dir, app) = twin("renamed", "02-order-ship-cancel", "buggy");
    update(&app);
    edit(
        &app.join(SERVICE),
        "  cancel(id: string) {",
        "  abort(id: string) {",
    );
    edit(
        &app.join("src/orders/orders.controller.ts"),
        "return this.orders.cancel(id);",
        "return this.orders.abort(id);",
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 1, "{json}");
    let gone = stale(&json);
    assert_eq!(
        gone,
        ORDER_FINDINGS
            .iter()
            .filter(|k| k.contains("OrdersService.cancel"))
            .map(|k| k.to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        new(&json).len(),
        4,
        "the cancel write's findings: {:?}",
        new(&json)
    );
}

/// A fixed write leaves its entries stale. That alone does not fail the
/// check; `--update-baseline` drops them and keeps the other entries'
/// `reason`.
#[test]
fn a_fixed_write_leaves_stale_entries_and_update_drops_them() {
    let (_dir, app) = twin("fixed", "02-order-ship-cancel", "buggy");
    update(&app);
    let path = app.join(BASELINE);
    let mut baseline = read_baseline(&app);
    for e in baseline["finding"].as_array_mut().expect("findings") {
        if key(e).contains("OrdersService.cancel") {
            e.as_table_mut()
                .expect("a table")
                .insert("reason".into(), "fix planned".into());
        }
    }
    fs::write(&path, toml::to_string(&baseline).expect("TOML")).expect("write");

    // The fixed twin's lock, on `ship` only.
    edit(
        &app.join(SERVICE),
        "  ship(id: string) {\n    return runTransaction(this.prisma, async (tx) => {\n",
        "  ship(id: string) {\n    return runTransaction(this.prisma, async (tx) => {\n      await tx.$queryRaw`SELECT id FROM \"Order\" WHERE id = ${id} FOR UPDATE`;\n",
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 0, "{json}");
    let gone = stale(&json);
    assert!(!gone.is_empty());
    assert!(
        gone.iter().all(|k| k.contains("OrdersService.ship")),
        "{gone:?}"
    );
    let text = String::from_utf8(anabasis(&app, &[]).stdout).expect("UTF-8");
    assert!(text.contains("no longer found"), "{text}");

    let rewritten = update(&app);
    let kept = rewritten["finding"].as_array().expect("findings");
    assert!(kept.iter().all(|e| !key(e).contains("OrdersService.ship")));
    assert!(
        kept.iter()
            .filter(|e| key(e).contains("OrdersService.cancel"))
            .all(|e| e.get("reason").and_then(toml::Value::as_str) == Some("fix planned")),
        "{kept:?}"
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 0);
    assert_eq!(stale(&json), Vec::<String>::new());
}

/// A dead status is named by the status, not by its line in the schema.
#[test]
fn a_dead_status_is_named_by_the_status() {
    let (_dir, app) = twin("dead", "04-booking-awaiting-payment", "buggy");
    let baseline = update(&app);
    assert!(
        entries(&baseline).contains(&"no-dead-state Booking AWAITING_PAYMENT dead-end".to_string()),
        "{:?}",
        entries(&baseline)
    );
    edit(
        &app.join("prisma/schema.prisma"),
        "enum BookingStatus {",
        "// The life of a booking.\nenum BookingStatus {",
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 0, "{json}");
}

/// A user promise is named `promise/<name>`, as in SARIF.
#[test]
fn a_user_promise_is_named_with_its_prefix() {
    let (_dir, app) = twin("user", "09-wallet-close-deposit", "buggy");
    let baseline = update(&app);
    assert!(
        entries(&baseline).contains(
            &"promise/closed-wallet-is-empty Wallet src/wallets/wallets.service.ts WalletsService.close"
                .to_string()
        ),
        "{:?}",
        entries(&baseline)
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 0, "{json}");
}

/// SARIF: known results are `unchanged` with an external suppression, new
/// ones `new`, and every result carries the baseline's name of its finding as
/// a fingerprint that survives moving code.
#[test]
fn sarif_carries_the_baseline_state() {
    let (_dir, app) = twin("sarif", "02-order-ship-cancel", "buggy");
    update(&app);
    let sarif = |app: &Path| -> (Value, i32) {
        let out = anabasis(app, &["--format", "sarif"]);
        (
            serde_json::from_slice(&out.stdout).expect("SARIF is JSON"),
            code(&out),
        )
    };
    let errors = |log: &Value| -> Vec<Value> {
        log["runs"][0]["results"]
            .as_array()
            .expect("results")
            .iter()
            .filter(|r| r["level"] == "error")
            .cloned()
            .collect()
    };
    let fingerprints = |results: &[Value]| -> Vec<String> {
        let mut f: Vec<String> = results
            .iter()
            .map(|r| {
                r["partialFingerprints"]["anabasisFinding/v1"]
                    .as_str()
                    .expect("a fingerprint")
                    .to_owned()
            })
            .collect();
        f.sort();
        f
    };

    let (log, code) = sarif(&app);
    assert_eq!(code, 0);
    let known = errors(&log);
    assert!(!known.is_empty());
    for r in &known {
        assert_eq!(r["baselineState"], "unchanged", "{r}");
        assert_eq!(r["suppressions"][0]["kind"], "external", "{r}");
    }
    assert_eq!(
        log["runs"][0]["properties"]["report"]["baseline"]["known"],
        9
    );

    edit(
        &app.join(SERVICE),
        "  /** Hands a paid order to the carrier. */",
        "  // moved\n\n  /** Hands a paid order to the carrier. */",
    );
    edit(
        &app.join(WEBHOOKS),
        "where: { id: event.orderId, status: OrderStatus.SHIPPED },",
        "where: { id: event.orderId },",
    );
    let (log, code) = sarif(&app);
    assert_eq!(code, 1);
    let results = errors(&log);
    let (fresh, kept): (Vec<Value>, Vec<Value>) = results
        .into_iter()
        .partition(|r| r["baselineState"] == "new");
    assert!(!fresh.is_empty());
    assert!(
        fresh.iter().all(|r| r["suppressions"].is_null()),
        "{fresh:?}"
    );
    assert_eq!(
        fingerprints(&kept),
        fingerprints(&known),
        "moving code keeps fingerprints"
    );
    let invalid: Vec<String> = sarif_schema()
        .iter_errors(&log)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(invalid.is_empty(), "{invalid:?}");

    // Two writes of one name in one function: two fingerprints.
    edit(
        &app.join(SERVICE),
        "      return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
        "      await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n      return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
    );
    let (log, _) = sarif(&app);
    let all = fingerprints(&errors(&log));
    let mut unique = all.clone();
    unique.dedup();
    assert_eq!(all, unique, "no two results share a fingerprint");
}

/// `--update-baseline` needs every finding, so it refuses `--changed`; a
/// baseline of an unknown version is an error, not an empty baseline.
#[test]
fn bad_input_is_an_error() {
    let (_dir, app) = twin("errors", "02-order-ship-cancel", "buggy");
    let out = anabasis(&app, &["--update-baseline", "--changed", "HEAD"]);
    assert_eq!(code(&out), 2);
    assert!(!app.join(BASELINE).exists());

    fs::write(app.join(BASELINE), "baseline = 99\n").expect("write");
    let out = anabasis(&app, &[]);
    assert_eq!(code(&out), 2, "{}", String::from_utf8_lossy(&out.stdout));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(BASELINE), "{err}");

    fs::write(
        app.join(BASELINE),
        "baseline = 1\n[[finding]]\npromise = \"terminal-is-final\"\n",
    )
    .expect("write");
    assert_eq!(code(&anabasis(&app, &[])), 2, "an entry without its entity");
}

/// `--update-baseline` replaces a file this anabasis cannot read (the error
/// `check` gives sends the user to it), and says the reasons are lost.
#[test]
fn update_replaces_an_unreadable_baseline() {
    let (_dir, app) = twin("unreadable", "02-order-ship-cancel", "buggy");
    fs::write(app.join(BASELINE), "baseline = 99\n").expect("write");
    let baseline = update(&app);
    assert_eq!(entries(&baseline), ORDER_FINDINGS);
    let text = String::from_utf8(anabasis(&app, &["--update-baseline"]).stdout).expect("UTF-8");
    assert!(
        !text.contains("could not be read"),
        "the new file reads: {text}"
    );
    fs::write(app.join(BASELINE), "baseline = 99\n").expect("write");
    let text = String::from_utf8(anabasis(&app, &["--update-baseline"]).stdout).expect("UTF-8");
    assert!(text.contains("could not be read"), "{text}");
}

/// `ship`'s body moved into a private method the extractor cannot follow:
/// the call becomes "anything may happen", listed as not covered.
fn make_ship_opaque(app: &Path) {
    edit(
        &app.join(SERVICE),
        "  ship(id: string) {\n    return runTransaction(",
        "  ship(id: string) {\n    return this.#doShip(id);\n  }\n\n  #doShip(id: string) {\n    return runTransaction(",
    );
}

/// A finding at code the extractor cannot follow is named `opaque`: an entry
/// made when the code was readable does not accept it, and an entry for it
/// says, in the file, that it accepts whatever that code does.
#[test]
fn a_finding_at_code_not_followed_is_opaque() {
    let (_dir, app) = twin("opaque", "02-order-ship-cancel", "buggy");
    update(&app);
    make_ship_opaque(&app);
    let (json, code) = report(&app, &[]);
    assert_eq!(
        code, 1,
        "readable entries do not accept opaque findings: {json}"
    );
    let fresh = new(&json);
    let at_call: Vec<String> = marks(&json)
        .into_iter()
        .filter(|m| m.contains(&format!("{SERVICE}:16:")))
        .collect();
    assert!(!at_call.is_empty());
    assert_eq!(
        fresh, at_call,
        "every finding at the call is new, and only those"
    );

    let baseline = update(&app);
    let opaque: Vec<&toml::Value> = baseline["finding"]
        .as_array()
        .expect("findings")
        .iter()
        .filter(|e| e.get("opaque").and_then(toml::Value::as_bool) == Some(true))
        .collect();
    assert!(!opaque.is_empty());
    assert!(
        opaque.iter().all(|e| key(e).contains("OrdersService.ship")),
        "{opaque:?}"
    );
    assert_eq!(report(&app, &[]).1, 0);

    // The same entries without the mark accept nothing at that call.
    let text = fs::read_to_string(app.join(BASELINE)).expect("the baseline");
    fs::write(app.join(BASELINE), text.replace("opaque = true\n", "")).expect("write");
    assert_eq!(report(&app, &[]).1, 1);
}

/// A write in a named function inside a method is named by the whole chain,
/// so two methods with a local `apply` keep apart.
#[test]
fn nested_functions_are_named_by_the_chain() {
    let (_dir, app) = twin("chain", "02-order-ship-cancel", "buggy");
    for method in ["ship", "cancel"] {
        edit(
            &app.join(SERVICE),
            &format!(
                "  {method}(id: string) {{\n    return runTransaction(this.prisma, async (tx) => {{"
            ),
            &format!("  {method}(id: string) {{\n    const apply = async (tx: Tx) => {{"),
        );
    }
    edit(
        &app.join(SERVICE),
        "      return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n    });",
        "      return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n    };\n    return runTransaction(this.prisma, apply);",
    );
    edit(
        &app.join(SERVICE),
        "      return tx.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });\n    });",
        "      return tx.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });\n    };\n    return runTransaction(this.prisma, apply);",
    );
    edit(
        &app.join(SERVICE),
        "import { runTransaction } from '../common/transaction.js';",
        "import { runTransaction, type Tx } from '../common/transaction.js';",
    );
    let baseline = update(&app);
    let renamed: Vec<String> = ORDER_FINDINGS
        .iter()
        .map(|k| {
            k.replace("OrdersService.ship", "OrdersService.ship/apply")
                .replace("OrdersService.cancel", "OrdersService.cancel/apply")
        })
        .collect();
    assert_eq!(entries(&baseline), renamed);
}

/// SARIF ranks two results of one name by line and column as numbers: a
/// new write past column 99 does not take the known one's fingerprint (by
/// text, `21:108` sorts before `21:29`).
#[test]
fn sarif_ranks_by_position_as_numbers() {
    let (_dir, app) = twin("rank", "02-order-ship-cancel", "buggy");
    let write = "tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } })";
    // The known write at column 29, alone first, then a twin at column 108.
    edit(
        &app.join(SERVICE),
        &format!("      return {write};"),
        &format!("      return id.length > 0 ? {write} : null;"),
    );
    update(&app);
    let known_fingerprints = |app: &Path| -> Vec<String> {
        let out = anabasis(app, &["--format", "sarif"]);
        let log: Value = serde_json::from_slice(&out.stdout).expect("SARIF is JSON");
        let mut f: Vec<String> = log["runs"][0]["results"]
            .as_array()
            .expect("results")
            .iter()
            .filter(|r| r["baselineState"] == "unchanged")
            .map(|r| {
                r["partialFingerprints"]["anabasisFinding/v1"]
                    .as_str()
                    .expect("a fingerprint")
                    .to_owned()
            })
            .collect();
        f.sort();
        f
    };
    let before = known_fingerprints(&app);
    edit(
        &app.join(SERVICE),
        &format!("      return id.length > 0 ? {write} : null;"),
        &format!("      return id.length > 0 ? {write} : {write};"),
    );
    let (json, code) = report(&app, &[]);
    assert_eq!(code, 1);
    let fresh = new(&json);
    assert!(
        fresh.iter().any(|m| m.contains("terminal-is-final")),
        "the twin breaks terminal-is-final too: {fresh:?}"
    );
    assert!(
        fresh.iter().all(|m| m.contains(&format!("{SERVICE}:21:1"))),
        "only the write at column 1xx is new: {fresh:?}"
    );
    assert_eq!(known_fingerprints(&app), before);
}
