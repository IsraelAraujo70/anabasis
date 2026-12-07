//! Every JSON document the binary prints opens with a field named after its
//! format, whose value is the version `docs/formats.md` gives it (#20), and
//! the shape of each (every key path, arrays collapsed) is pinned for that
//! version in `tests/fixtures/formats/<field>-v<version>.keys`: a shape
//! change fails here until the version goes up or the change is declared
//! free-text-only. `ANABASIS_UPDATE_KEYS=1` rewrites the files.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

use common::{BIN, TempDir, documented_version};
use serde_json::Value;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository")
}

fn case(variant: &str) -> PathBuf {
    corpus("02-order-ship-cancel", variant)
}

fn corpus(case: &str, variant: &str) -> PathBuf {
    repo().join("corpus/cases").join(case).join(variant)
}

/// Every key path of `v`, array elements as `[]`.
fn paths(v: &Value, at: &str, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                let p = format!("{at}.{k}");
                out.insert(p.clone());
                paths(v, &p, out);
            }
        }
        Value::Array(a) => {
            for v in a {
                paths(v, &format!("{at}[]"), out);
            }
        }
        _ => {}
    }
}

/// The key paths of `docs` are the ones pinned for the documented version
/// of `field`.
fn same_shape(field: &str, docs: &[Value]) {
    let mut seen = BTreeSet::new();
    for d in docs {
        paths(d, "", &mut seen);
    }
    let text: String = seen.iter().map(|p| format!("{p}\n")).collect();
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "tests/fixtures/formats/{field}-v{}.keys",
        documented_version(field)
    ));
    if std::env::var_os("ANABASIS_UPDATE_KEYS").is_some() {
        fs::create_dir_all(file.parent().expect("a parent")).expect("the directory");
        fs::write(&file, &text).expect("write the keys");
    }
    let pinned = fs::read_to_string(&file).unwrap_or_default();
    let pinned: BTreeSet<String> = pinned.lines().map(str::to_owned).collect();
    let added: Vec<&String> = seen.difference(&pinned).collect();
    let gone: Vec<&String> = pinned.difference(&seen).collect();
    assert!(
        added.is_empty() && gone.is_empty(),
        "the shape of `{field}` differs from {}:\n  new: {added:?}\n  gone: {gone:?}\nA shape change bumps `{field}` in docs/formats.md (and the code), with a CHANGELOG entry; then rerun with ANABASIS_UPDATE_KEYS=1 to pin the new version",
        file.display()
    );
}

/// Runs the binary and returns its stdout, checking the exit code.
fn run(args: &[&std::ffi::OsStr], code: i32) -> String {
    let out = Command::new(BIN)
        .args(args)
        .output()
        .expect("the binary runs");
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("stdout is UTF-8")
}

/// `text` is one JSON object whose first field is `field`, holding the
/// documented version.
fn opens_with_version(text: &str, field: &str) -> Value {
    let version = documented_version(field);
    let compact = text.split_whitespace().collect::<String>();
    let start = format!("{{\"{field}\":{version},");
    assert!(
        compact.starts_with(&start),
        "expected the document to open with {start}, got {}",
        &compact[..compact.len().min(80)]
    );
    let json: Value = serde_json::from_str(text).expect("one JSON document");
    assert_eq!(json[field], version);
    json
}

#[test]
fn the_ir_carries_its_version() {
    let text = run(&["extract".as_ref(), case("buggy").as_os_str()], 0);
    let ir = opens_with_version(&text, "ir");
    assert_eq!(u64::from(anabasis::ir::VERSION), documented_version("ir"));
    let wallet = run(
        &[
            "extract".as_ref(),
            corpus("09-wallet-close-deposit", "buggy").as_os_str(),
        ],
        0,
    );
    let wallet = opens_with_version(&wallet, "ir");
    // 03: a message trigger and a lock on a computed key.
    let keys = run(
        &[
            "extract".as_ref(),
            corpus("03-account-lock-keys", "buggy").as_os_str(),
        ],
        0,
    );
    let keys = opens_with_version(&keys, "ir");
    // 35: a step promise, `ever`, and a field only a write's filter tests.
    let jobs = run(
        &[
            "extract".as_ref(),
            corpus("35-job-step-history", "fixed").as_os_str(),
        ],
        0,
    );
    let jobs = opens_with_version(&jobs, "ir");
    // A decimal field (`type`, `scale`) and a decimal literal (`dec`).
    let decimals = run(
        &[
            "extract".as_ref(),
            repo()
                .join("crates/anabasis/tests/fixtures/unrecognized-values")
                .as_os_str(),
        ],
        0,
    );
    let decimals = opens_with_version(&decimals, "ir");
    // 40: a time field, the clock, a wait and a lease.
    let lease = run(
        &[
            "extract".as_ref(),
            corpus("40-job-lease", "fixed").as_os_str(),
        ],
        0,
    );
    let lease = opens_with_version(&lease, "ir");
    // 39: a provider, a callback, a call that asks it, tests of what it said.
    let provider = run(
        &[
            "extract".as_ref(),
            corpus("39-payment-honest-provider", "buggy").as_os_str(),
        ],
        0,
    );
    let provider = opens_with_version(&provider, "ir");
    // 20, 21, 24: a compare-and-set, a field only a write sets, an enum field.
    // 29, 31: counts and sums of related rows, in promises and in the code.
    let precise: Vec<Value> = [
        "20-order-cas-webhook",
        "21-payment-provider-ref",
        "24-ledger-entry-type",
        "29-ledger-double-post",
        "31-transfer-lock-parent",
        // 33, 34: a relation filter, a list's `some`, a promise through a
        // relation, a lock that throws.
        "33-job-queue-paused",
        "34-job-claim-parent-filter",
        // 32: a related model's unique keys, a create that skips a taken key.
        "32-refund-unique",
    ]
    .iter()
    .map(|c| {
        let text = run(&["extract".as_ref(), corpus(c, "fixed").as_os_str()], 0);
        opens_with_version(&text, "ir")
    })
    .collect();
    // 37, 38: a consumer fed by an outbox, an insert that skips duplicates,
    // a count of related rows; a call a promise counts.
    let counted: Vec<Value> = ["37-order-outbox-ship", "38-job-paid-call"]
        .iter()
        .map(|c| {
            let text = run(&["extract".as_ref(), corpus(c, "fixed").as_os_str()], 0);
            opens_with_version(&text, "ir")
        })
        .collect();
    // A `try` with an early return: a block and a leave (#115).
    let blocks = run(
        &[
            "extract".as_ref(),
            repo()
                .join("crates/anabasis/tests/fixtures/try-return")
                .as_os_str(),
        ],
        0,
    );
    assert!(blocks.contains("\"leave\""), "{blocks}");
    let blocks = opens_with_version(&blocks, "ir");
    // `void` work: write summaries, a havoc with the fields it may set (#125).
    let summaries = run(
        &[
            "extract".as_ref(),
            repo()
                .join("crates/anabasis/tests/fixtures/void-summary")
                .as_os_str(),
        ],
        0,
    );
    assert!(summaries.contains("\"fields\""), "{summaries}");
    let summaries = opens_with_version(&summaries, "ir");
    // Exact uncovered entry: a pure lock outside a transaction (`exact: true`, #164).
    let exact_dir = TempDir::new("formats-exact-uncovered-ir");
    let exact_app = exact_dir.0.join("app");
    common::copy_project(&corpus("22-order-uuidv7", "fixed"), &exact_app);
    let exact_svc = exact_app.join("src/orders/orders.service.ts");
    let orig_svc = fs::read_to_string(&exact_svc).expect("orders.service.ts");
    let svc_src = orig_svc
        .replacen(
            "this.prisma.$transaction(async (tx) => {",
            "(async (tx) => {",
            1,
        )
        .replacen("    });", "    })(this.prisma);", 1);
    assert_ne!(svc_src, orig_svc);
    fs::write(&exact_svc, svc_src).expect("write unwrapped lock");
    let exact_ir_text = run(&["extract".as_ref(), exact_app.as_os_str()], 0);
    assert!(exact_ir_text.contains("\"exact\": true"), "{exact_ir_text}");
    let exact_ir = opens_with_version(&exact_ir_text, "ir");
    // 222: declared `[trust]` assumptions (`assumptions[]`).
    let trusted_ir_text = run(
        &[
            "extract".as_ref(),
            corpus("222-order-trusted-event-bus", "fixed").as_os_str(),
        ],
        0,
    );
    assert!(
        trusted_ir_text.contains("\"assumptions\""),
        "{trusted_ir_text}"
    );
    let trusted_ir = opens_with_version(&trusted_ir_text, "ir");
    let mut docs = vec![
        ir, wallet, keys, decimals, lease, provider, jobs, blocks, summaries, exact_ir, trusted_ir,
    ];
    docs.extend(precise);
    docs.extend(counted);
    same_shape("ir", &docs);
}

#[test]
fn the_check_report_carries_its_version() {
    let text = run(
        &[
            "check".as_ref(),
            case("buggy").as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    let report = opens_with_version(&text, "check");
    assert_eq!(report["entities"][0]["entity"], "Order");
    let wallet = run(
        &[
            "check".as_ref(),
            corpus("09-wallet-close-deposit", "buggy").as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    let wallet = opens_with_version(&wallet, "check");
    // 42: a promise whose model was refined (`refinements`).
    let refined = run(
        &[
            "check".as_ref(),
            corpus("42-cegar-voucher-top-up", "fixed").as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        0,
    );
    let refined = opens_with_version(&refined, "check");
    assert!(
        refined["promises"][0]["refinements"].is_array(),
        "{refined}"
    );
    // 222: declared `[trust]` assumptions in check report.
    let trusted_check_text = run(
        &[
            "check".as_ref(),
            corpus("222-order-trusted-event-bus", "fixed").as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        0,
    );
    let trusted_check = opens_with_version(&trusted_check_text, "check");
    assert!(trusted_check["assumptions"].is_array(), "{trusted_check}");
    // 04: a dead status (a `state` finding); 06: not-covered entries.
    let mut docs = vec![report, wallet, refined, trusted_check];
    for case in ["04-booking-awaiting-payment", "06-ticket-raw-autoclose"] {
        let text = run(
            &[
                "check".as_ref(),
                corpus(case, "buggy").as_os_str(),
                "--format".as_ref(),
                "json".as_ref(),
            ],
            1,
        );
        docs.push(opens_with_version(&text, "check"));
    }
    // A baseline (#47) that accepts all but one finding, and holds one entry
    // no finding matches: known, new and stale all appear.
    let dir = TempDir::new("formats-baseline");
    let app = dir.0.join("app");
    common::copy_project(&case("buggy"), &app);
    fs::write(
        app.join("anabasis.baseline.toml"),
        r#"baseline = 1

[[finding]]
promise = "transition-is-guarded"
entity = "Order"
file = "src/orders/orders.service.ts"
function = "OrdersService.ship"
reason = "accepted"

[[finding]]
promise = "terminal-is-final"
entity = "Order"
file = "src/orders/orders.service.ts"
function = "OrdersService.gone"
transition = "CANCELLED -> SHIPPED"
opaque = true

[[finding]]
promise = "no-dead-state"
entity = "Order"
state = "PAID"
dead = "dead-end"
reason = "no longer found either"
"#,
    )
    .expect("write the baseline");
    let text = run(
        &[
            "check".as_ref(),
            app.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    let with_baseline = opens_with_version(&text, "check");
    assert_eq!(with_baseline["baseline"]["known"], 1);
    assert_eq!(
        with_baseline["baseline"]["stale"].as_array().map(Vec::len),
        Some(2)
    );
    docs.push(with_baseline);
    // An empty baseline on 09: user-promise findings carry their mark.
    let wallet = dir.0.join("wallet");
    common::copy_project(&corpus("09-wallet-close-deposit", "buggy"), &wallet);
    fs::write(wallet.join("anabasis.baseline.toml"), "baseline = 1\n").expect("write");
    let text = run(
        &[
            "check".as_ref(),
            wallet.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    docs.push(opens_with_version(&text, "check"));
    // `--entity` lists the entities it left out.
    let fixture = repo().join("crates/anabasis/tests/fixtures/two-entities");
    let text = run(
        &[
            "check".as_ref(),
            fixture.as_os_str(),
            "--entity".as_ref(),
            "Order".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        0,
    );
    let selected = opens_with_version(&text, "check");
    assert_eq!(selected["not_selected"][0], "Invoice");
    docs.push(selected);
    // A declared scope (#102): on an entity (52) and on a user promise (08
    // with its restock left out).
    let text = run(
        &[
            "check".as_ref(),
            corpus("52-payment-admin-scope", "fixed").as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        0,
    );
    let scoped = opens_with_version(&text, "check");
    assert!(
        scoped["entities"][0]["scope"]["excluded"].is_array(),
        "{scoped}"
    );
    docs.push(scoped);
    let stock = dir.0.join("stock");
    common::copy_project(&corpus("08-stock-oversell", "fixed"), &stock);
    let config = stock.join("anabasis.toml");
    let mut text = fs::read_to_string(&config).unwrap_or_default();
    text.push_str("\n[scope]\nexclude = [{ method = \"ProductsController.restock\" }]\n");
    fs::write(&config, text).expect("write the scope");
    let text = run(
        &[
            "check".as_ref(),
            stock.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        0,
    );
    let stock = opens_with_version(&text, "check");
    assert!(
        stock["promises"][0]["scope"]["excluded"].is_array(),
        "{stock}"
    );
    docs.push(stock);
    // The havoc step's findings (#143): a `havoc` finding and a user
    // promise's `places`, each place with its call path; with an empty
    // baseline, each place carries its marks.
    let havocs = dir.0.join("havocs");
    common::copy_fixture("havoc-places", &havocs);
    for baseline in [false, true] {
        if baseline {
            fs::write(havocs.join("anabasis.baseline.toml"), "baseline = 1\n").expect("write");
        }
        let text = run(
            &[
                "check".as_ref(),
                havocs.as_os_str(),
                "--format".as_ref(),
                "json".as_ref(),
            ],
            1,
        );
        let report = opens_with_version(&text, "check");
        let grouped = |findings: &Value, key: &str| {
            findings
                .as_array()
                .is_some_and(|fs| fs.iter().any(|f| f[key].is_array()))
        };
        assert!(
            report["entities"][0]["promises"]
                .as_array()
                .expect("promises")
                .iter()
                .any(|p| grouped(&p["findings"], "places")),
            "{report}"
        );
        assert!(
            grouped(&report["promises"][0]["findings"], "places"),
            "{report}"
        );
        docs.push(report);
    }
    // Hand-written TLA+ refinement checks (#25): passing and violated (with
    // numeric values, call chains, and scope).
    let ref_ledger = dir.0.join("ref-ledger");
    common::copy_fixture("refine-ledger/buggy", &ref_ledger);
    let text = run(
        &[
            "check".as_ref(),
            ref_ledger.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    let report = opens_with_version(&text, "check");
    assert!(report["refinements"].is_array(), "{report}");
    docs.push(report);
    let ref_escrow_buggy = dir.0.join("ref-escrow-buggy");
    common::copy_fixture("refine-escrow/buggy", &ref_escrow_buggy);
    let text = run(
        &[
            "check".as_ref(),
            ref_escrow_buggy.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    docs.push(opens_with_version(&text, "check"));
    let ref_scoped = dir.0.join("ref-scoped");
    common::copy_fixture("refine-escrow/fixed", &ref_scoped);
    let mut cfg_text = fs::read_to_string(ref_scoped.join("anabasis.toml")).unwrap();
    cfg_text.push_str("\n[scope]\nexclude = [{ method = \"EscrowsController.refund\" }]\n");
    fs::write(ref_scoped.join("anabasis.toml"), cfg_text).unwrap();
    let text = run(
        &[
            "check".as_ref(),
            ref_scoped.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    let report = opens_with_version(&text, "check");
    assert_eq!(report["refinements"][0]["verdict"], "holds");
    assert!(
        report["refinements"][0]["scope"]["excluded"].is_array(),
        "{report}"
    );
    docs.push(report);
    // Exact uncovered entry (`uncovered[].exact`, #164).
    let exact_check_app = dir.0.join("exact-uncovered-check");
    common::copy_project(&corpus("22-order-uuidv7", "fixed"), &exact_check_app);
    let exact_svc = exact_check_app.join("src/orders/orders.service.ts");
    let orig_svc = fs::read_to_string(&exact_svc).expect("orders.service.ts");
    let svc_src = orig_svc
        .replacen(
            "this.prisma.$transaction(async (tx) => {",
            "(async (tx) => {",
            1,
        )
        .replacen("    });", "    })(this.prisma);", 1);
    assert_ne!(svc_src, orig_svc);
    fs::write(&exact_svc, svc_src).expect("write unwrapped lock");
    let text = run(
        &[
            "check".as_ref(),
            exact_check_app.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ],
        1,
    );
    assert!(text.contains("\"exact\": true"), "{text}");
    docs.push(opens_with_version(&text, "check"));
    same_shape("check", &docs);
}

#[test]
fn the_conform_report_carries_its_version() {
    let dir = TempDir::new("formats-conform");
    // `trace` is the stored trace of `case`'s `variant` twin, read against
    // the `fixed` twin.
    let conform = |case: &str, variant: &str, code: i32| {
        let stored = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/traces")
            .join(case)
            .join(format!("{variant}.jsonl"));
        let text = fs::read_to_string(&stored)
            .unwrap_or_else(|e| panic!("{}: {e}", stored.display()))
            .replace("{repo}", &repo().to_string_lossy())
            // The fixed twin keeps the buggy one's lines, so its stack
            // frames point at the same statements.
            .replace("/buggy/", "/fixed/");
        let trace = dir.0.join(format!("{case}-{variant}.jsonl"));
        fs::write(&trace, text).expect("write the trace");
        let out = run(
            &[
                "conform".as_ref(),
                corpus(case, "fixed").as_os_str(),
                trace.as_os_str(),
                "--format".as_ref(),
                "json".as_ref(),
            ],
            code,
        );
        opens_with_version(&out, "conform")
    };
    let conforms = conform("02-order-ship-cancel", "fixed", 0);
    assert!(conforms["rows"].as_array().is_some_and(|r| !r.is_empty()));
    let leaves = conform("01-payment-late-failure", "buggy", 1);
    same_shape("conform", &[conforms, leaves]);
}

#[test]
fn each_watch_line_carries_its_version() {
    let mut child = Command::new(BIN)
        .arg("watch")
        .arg(case("fixed"))
        .args(["--format", "json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("the binary runs");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(Duration::from_secs(60));
    let _ = child.kill();
    let _ = child.wait();
    let line = line.expect("the watch printed within 60 s");
    let cycle = opens_with_version(&line, "watch");
    assert_eq!(cycle["report"]["check"], documented_version("check"));
    same_shape("watch", &[cycle]);
}
