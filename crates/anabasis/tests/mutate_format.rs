//! Versioned format (`"mutate": 2`) schema/key-path pinning and score threshold
//! (`--min-score` / `[mutate] min_score`) integration tests.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use anabasis::mutate::{self, Options, Status};
use common::{BIN, TempDir, case_twin, copy_fixture, copy_project, documented_version};
use serde_json::Value;

/// Every key path of `v`, array elements as `[]` (mirrors `tests/formats.rs`).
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

fn opens_with_mutate_version(text: &str) -> Value {
    let version = documented_version("mutate");
    let compact = text.split_whitespace().collect::<String>();
    let start = format!("{{\"mutate\":{version},");
    assert!(
        compact.starts_with(&start),
        "expected JSON document to open with {start}, got {}",
        &compact[..compact.len().min(80)]
    );
    let json: Value = serde_json::from_str(text).expect("valid JSON document");
    assert_eq!(json["mutate"], version);
    json
}

fn run_cli(args: &[&std::ffi::OsStr], expected_code: i32) -> String {
    let out = Command::new(BIN).args(args).output().expect("binary runs");
    assert_eq!(
        out.status.code(),
        Some(expected_code),
        "expected exit {expected_code}, got {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("stdout UTF-8")
}

#[test]
fn mutate_report_v2_carries_documented_version_and_pinned_shape() {
    let version = documented_version("mutate");
    assert_eq!(u64::from(mutate::VERSION), version);
    assert_eq!(version, 2);

    let mut docs = Vec::new();

    // 1. Killed + Survived (09-wallet-close-deposit/fixed), without threshold.
    let wallet = case_twin("09-wallet-close-deposit", "fixed");
    let text = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            wallet.as_os_str(),
        ],
        1,
    );
    let doc_wallet = opens_with_mutate_version(&text);
    assert!(doc_wallet.get("threshold").is_none());
    docs.push(doc_wallet);

    // 2. With threshold configured (`--min-score 50`, met -> exit 0).
    let text = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--min-score".as_ref(),
            "50".as_ref(),
            wallet.as_os_str(),
        ],
        0,
    );
    let doc_threshold = opens_with_mutate_version(&text);
    assert_eq!(doc_threshold["threshold"]["min_score"], 0.5);
    assert_eq!(doc_threshold["threshold"]["met"], true);
    docs.push(doc_threshold);

    // 3. NotModeled (25-order-ambient-tx/fixed has a non-exact `not_modeled`
    //    mutant with `why` when unwrapping the ambient wrapper's own `$transaction`).
    let ambient = case_twin("25-order-ambient-tx", "fixed");
    let text = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--operator".as_ref(),
            "unwrap-transaction".as_ref(),
            ambient.as_os_str(),
        ],
        3,
    );
    let doc_not_modeled = opens_with_mutate_version(&text);
    assert_eq!(
        doc_not_modeled["score"]["not_modeled"], 1,
        "{doc_not_modeled}"
    );
    docs.push(doc_not_modeled);

    // 4. NotCovered + Unknown under `--entity` + `original.too_large` (33-job-queue-paused/fixed).
    let dir = TempDir::new("mutate-format-shape");
    let app = dir.0.join("app");
    copy_project(&case_twin("33-job-queue-paused", "fixed"), &app);
    let toml_path = app.join("anabasis.toml");
    let mut toml = fs::read_to_string(&toml_path).expect("toml");
    toml.push_str("\n[check.budget]\nstates = 5\n");
    fs::write(&toml_path, toml).expect("write toml");
    let text = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            app.as_os_str(),
        ],
        1,
    );
    let doc_budget = opens_with_mutate_version(&text);
    assert!(
        doc_budget["original"]["too_large"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "{doc_budget}"
    );
    docs.push(doc_budget);

    // 5. Transition-table / built-in finding fields (`transition`, `file`, `function`, `promise`, `entity`).
    let cas = case_twin("20-order-cas-webhook", "fixed");
    let text = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            cas.as_os_str(),
        ],
        0,
    );
    docs.push(opens_with_mutate_version(&text));

    // 6. A `no-dead-state` kill so `killed_by[].state` and `killed_by[].dead`
    //    are exercised and pinned in `mutate-v2.keys`: widening `status: { in: [...] }`
    //    or dropping a guard makes a non-terminal status newly reachable as a
    //    `dead-end`, OR dropping a guard breaks a previously unreachable status.
    let dead_app = dir.0.join("dead-state");
    fs::create_dir_all(dead_app.join("prisma")).expect("prisma");
    fs::create_dir_all(dead_app.join("src")).expect("src");
    fs::write(
        dead_app.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\
         enum TaskStatus {\n  OPEN\n  STUCK\n  DONE\n}\n\
         model Task {\n  id String @id\n  status TaskStatus @default(OPEN)\n}\n",
    )
    .expect("schema");
    fs::write(
        dead_app.join("anabasis.toml"),
        "[entities.Task]\nterminal = [\"DONE\"]\n\
         [entry_points]\nmode = \"generic\"\n",
    )
    .expect("toml");
    // Original: `OPEN` -> `DONE` (with `STUCK` unreachable -> 1 original finding:
    // `dead: "unreachable"`). Dropping `status: 'DONE'` from `jam` lets `OPEN`
    // transition into `STUCK`, turning `STUCK` from `unreachable` into a NEW
    // `dead-end` finding (`killed_by` carries `state` and `dead`)!
    fs::write(
        dead_app.join("src/tasks.service.ts"),
        "import { PrismaClient } from '@prisma/client';\n\
         export class TasksService {\n\
           constructor(private readonly prisma: PrismaClient) {}\n\
           async create() {\n\
             return this.prisma.task.create({ data: {} });\n\
           }\n\
           async finish(id: string) {\n\
             return this.prisma.task.updateMany({\n\
               where: { id, status: 'OPEN' },\n\
               data: { status: 'DONE' },\n\
             });\n\
           }\n\
           async jam(id: string) {\n\
             return this.prisma.task.updateMany({\n\
               where: { id, status: 'STUCK' },\n\
               data: { status: 'STUCK' },\n\
             });\n\
           }\n\
         }\n",
    )
    .expect("tasks");
    let text = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--operator".as_ref(),
            "drop-status-guard".as_ref(),
            dead_app.as_os_str(),
        ],
        0,
    );
    let doc_dead = opens_with_mutate_version(&text);
    assert!(
        doc_dead["mutants"].as_array().is_some_and(|ms| {
            ms.iter().any(|m| {
                m["killed_by"].as_array().is_some_and(|kb| {
                    kb.iter()
                        .any(|e| e.get("state").is_some() && e.get("dead").is_some())
                })
            })
        }),
        "expected a no-dead-state kill carrying `state` and `dead`: {doc_dead}"
    );
    docs.push(doc_dead);

    // 7. A hand-written `.tla` refinement kill (`refine-ledger/fixed`) so
    //    `killed_by[].kind` and `killed_by[].property` are exercised and pinned
    //    in `mutate-v2.keys`.
    let ledger = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/refine-ledger/fixed");
    let text = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--operator".as_ref(),
            "relax-conditional-update".as_ref(),
            ledger.as_os_str(),
        ],
        0,
    );
    let doc_refine = opens_with_mutate_version(&text);
    assert!(
        doc_refine["mutants"].as_array().is_some_and(|ms| {
            ms.iter().any(|m| {
                m["killed_by"].as_array().is_some_and(|kb| {
                    kb.iter().any(|e| {
                        e["promise"]
                            .as_str()
                            .is_some_and(|p| p.starts_with("refinement/"))
                            && e.get("kind").is_some()
                            && e.get("property").is_some()
                    })
                })
            })
        }),
        "expected a refinement kill carrying `kind` and `property`: {doc_refine}"
    );
    docs.push(doc_refine);

    let mut seen = BTreeSet::new();
    for d in &docs {
        paths(d, "", &mut seen);
    }
    let key_text: String = seen.iter().map(|p| format!("{p}\n")).collect();
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/fixtures/mutate-v{version}.keys"));
    if std::env::var_os("ANABASIS_UPDATE_KEYS").is_some() {
        fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        fs::write(&file, &key_text).expect("write keys");
    }
    let pinned = fs::read_to_string(&file)
        .unwrap_or_else(|e| panic!("missing {}: {e}\nseen:\n{key_text}", file.display()));
    let pinned: BTreeSet<String> = pinned.lines().map(str::to_owned).collect();
    let added: Vec<&String> = seen.difference(&pinned).collect();
    let gone: Vec<&String> = pinned.difference(&seen).collect();
    assert!(
        added.is_empty() && gone.is_empty(),
        "the shape of `mutate` differs from {}:\n  new: {added:?}\n  gone: {gone:?}\nBump `mutate` in docs/formats.md and mutate::VERSION with a CHANGELOG entry, then rerun with ANABASIS_UPDATE_KEYS=1",
        file.display()
    );
}

#[test]
fn cli_and_config_min_score_boundaries_and_validation() {
    let dir = TempDir::new("mutate-threshold-cli");
    let wallet = dir.0.join("wallet");
    copy_project(&case_twin("09-wallet-close-deposit", "fixed"), &wallet);

    // 09-wallet-close-deposit/fixed has 4 killed, 3 survived, 0 no-verdict -> 4/7 (~57.142857%).
    // Without threshold: exits 1 and omits `threshold`.
    let default_out = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            wallet.as_os_str(),
        ],
        1,
    );
    let default_json: Value = serde_json::from_str(&default_out).expect("json");
    assert!(default_json.get("threshold").is_none());

    // Below actual score (57.1% < 57.1428...%): met -> exit 0.
    let pass_out = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--min-score".as_ref(),
            "57.1".as_ref(),
            wallet.as_os_str(),
        ],
        0,
    );
    let pass_json: Value = serde_json::from_str(&pass_out).expect("json");
    assert_eq!(pass_json["threshold"]["met"], true);

    // Above actual score (57.2% > 57.1428...%): not met -> exit 1.
    let fail_out = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--min-score".as_ref(),
            "57.2".as_ref(),
            wallet.as_os_str(),
        ],
        1,
    );
    let fail_json: Value = serde_json::from_str(&fail_out).expect("json");
    assert_eq!(fail_json["threshold"]["met"], false);

    // 0% threshold passes even 0% score (tested on --operator unwrap-transaction, 0 killed / 1 survived).
    let zero_out = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--operator".as_ref(),
            "unwrap-transaction".as_ref(),
            "--min-score".as_ref(),
            "0".as_ref(),
            wallet.as_os_str(),
        ],
        0,
    );
    let zero_json: Value = serde_json::from_str(&zero_out).expect("json");
    assert_eq!(zero_json["score"]["score"], 0.0);
    assert_eq!(zero_json["threshold"]["min_score"], 0.0);
    assert_eq!(zero_json["threshold"]["met"], true);

    // Empty mutants (`--operator drop-row-lock` on 20-order-cas-webhook) with `--min-score 80`:
    // `score` is null, `threshold.met` is null, exit 0.
    let cas = case_twin("20-order-cas-webhook", "fixed");
    let empty_out = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--operator".as_ref(),
            "drop-row-lock".as_ref(),
            "--min-score".as_ref(),
            "80".as_ref(),
            cas.as_os_str(),
        ],
        0,
    );
    let empty_json: Value = serde_json::from_str(&empty_out).expect("json");
    assert!(empty_json["score"]["score"].is_null());
    assert!(empty_json["threshold"]["met"].is_null());

    // Exact boundary: 20-order-cas-webhook has 2 killed of 2 (100%):
    // `--min-score 100` -> exact boundary met -> exit 0!
    let exact_100 = run_cli(
        &[
            "mutate".as_ref(),
            "--format".as_ref(),
            "json".as_ref(),
            "--min-score".as_ref(),
            "100".as_ref(),
            cas.as_os_str(),
        ],
        0,
    );
    let exact_100_json: Value = serde_json::from_str(&exact_100).expect("json");
    assert_eq!(exact_100_json["threshold"]["min_score"], 1.0);
    assert_eq!(exact_100_json["threshold"]["met"], true);

    // `[mutate] min_score` in `anabasis.toml`, overridden by CLI `--min-score`.
    let toml_path = wallet.join("anabasis.toml");
    let mut toml = fs::read_to_string(&toml_path).expect("toml");
    toml.push_str("\n[mutate]\nmin_score = 50\n");
    fs::write(&toml_path, toml).expect("write toml");
    // Config says 50 -> meets threshold -> exit 0!
    run_cli(&["mutate".as_ref(), wallet.as_os_str()], 0);
    // CLI overrides config to 90 -> below threshold -> exit 1!
    run_cli(
        &[
            "mutate".as_ref(),
            "--min-score".as_ref(),
            "90".as_ref(),
            wallet.as_os_str(),
        ],
        1,
    );

    // Invalid CLI `--min-score` values rejected at boundary with exit 2.
    for bad in ["-1", "-0.1", "100.1", "101", "NaN", "inf", "abc"] {
        let out = Command::new(BIN)
            .args(["mutate", "--min-score", bad])
            .arg(&cas)
            .output()
            .expect("binary runs");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for --min-score {bad}, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Invalid `[mutate] min_score` in `anabasis.toml` rejected with exit 2.
    let bad_cfg = dir.0.join("bad-cfg");
    copy_fixture("two-entities", &bad_cfg);
    let mut t = fs::read_to_string(bad_cfg.join("anabasis.toml")).expect("toml");
    t.push_str("\n[mutate]\nmin_score = 120.0\n");
    fs::write(bad_cfg.join("anabasis.toml"), t).expect("write bad toml");
    let out = Command::new(BIN)
        .args(["mutate"])
        .arg(&bad_cfg)
        .output()
        .expect("binary runs");
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 for invalid config min_score, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn threshold_interaction_with_not_covered_and_unknown() {
    let dir = TempDir::new("mutate-threshold-interactions");

    // 1. `not_covered` counts in `score`'s denominator: on `two-entities` copy,
    //    `Order` has 2 killed mutants. Add 2 `not_covered` mutants -> 2/4 = 50%
    //    overall score vs 100% covered_score.
    let app = dir.0.join("not-covered");
    copy_fixture("two-entities", &app);
    let mut mutants = mutate::generate(&app).expect("generate");
    mutants.retain(|m| m.at.file.contains("orders"));
    assert_eq!(mutants.len(), 2);
    // Add two no-op comment-only / message-only mutants (not_covered).
    let src_path = app.join("src/orders.controller.ts");
    let mut src = fs::read_to_string(&src_path).expect("src");
    src.push_str("\nexport const LABEL = 'hello';\n");
    fs::write(&src_path, &src).expect("write src");
    let pos = src.find("'hello'").expect("pos");
    for _ in 0..2 {
        mutants.push(mutate::Mutant {
            operator: mutate::Operator::RelaxConditionalUpdate,
            at: anabasis::ir::Loc {
                file: "src/orders.controller.ts".into(),
                line: 29,
                column: 22,
            },
            what: "changes unused constant".into(),
            edits: vec![mutate::Edit {
                start: pos,
                end: pos + "'hello'".len(),
                text: "'world'".into(),
            }],
        });
    }
    let opts_fail = Options {
        entities: vec!["Order".into()],
        min_score: Some(51.0),
        ..Options::default()
    };
    let r_fail = mutate::check_mutants(&app, &opts_fail, mutants.clone()).expect("run");
    assert_eq!(r_fail.score.killed, 2);
    assert_eq!(r_fail.score.not_covered, 2);
    assert_eq!(r_fail.score.covered_score, Some(1.0));
    assert_eq!(r_fail.score.score, Some(0.5));
    assert_eq!(r_fail.threshold.as_ref().unwrap().met, Some(false));
    assert_eq!(r_fail.exit_code(), 1);

    let opts_exact = Options {
        entities: vec!["Order".into()],
        min_score: Some(50.0),
        ..Options::default()
    };
    let r_exact = mutate::check_mutants(&app, &opts_exact, mutants).expect("run");
    assert_eq!(r_exact.threshold.as_ref().unwrap().met, Some(true));
    assert_eq!(r_exact.exit_code(), 0);

    // 2. `unknown` (over budget) NEVER silently exits 0 even when threshold is met:
    //    `33-job-queue-paused/fixed` with tight budget (`states = 5, exit = 7`).
    let over = dir.0.join("over-budget");
    copy_project(&case_twin("33-job-queue-paused", "fixed"), &over);
    let toml_path = over.join("anabasis.toml");
    let mut toml = fs::read_to_string(&toml_path).expect("toml");
    toml.push_str("\n[check.budget]\nstates = 5\nexit = 7\n");
    fs::write(&toml_path, toml).expect("write toml");

    let r_met_with_unknown = mutate::mutate_project(
        &over,
        &Options {
            min_score: Some(0.0),
            ..Options::default()
        },
    )
    .expect("run");
    assert!(
        r_met_with_unknown.score.unknown > 0,
        "expected unknown mutants: {:?}",
        r_met_with_unknown.score
    );
    assert_eq!(
        r_met_with_unknown.threshold.as_ref().unwrap().met,
        Some(true)
    );
    assert_eq!(
        r_met_with_unknown.exit_code(),
        7,
        "unknown mutant must exit with [check.budget] exit even when min_score is met"
    );

    // Threshold NOT met with `unknown` exits 1 (failure precedes no_verdict_exit).
    let r_fail_with_unknown = mutate::mutate_project(
        &over,
        &Options {
            min_score: Some(100.0),
            ..Options::default()
        },
    )
    .expect("run");
    assert!(r_fail_with_unknown.score.unknown > 0);
    assert_eq!(
        r_fail_with_unknown.threshold.as_ref().unwrap().met,
        Some(false)
    );
    assert_eq!(r_fail_with_unknown.exit_code(), 1);
    assert!(
        r_fail_with_unknown
            .mutants
            .iter()
            .any(|o| o.status == Status::Unknown)
    );
}
