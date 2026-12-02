//! Black-box invariants for havoc-subsumed findings (#143).
//!
//! Runs the `anabasis` binary on `tests/fixtures/havoc-places`, where all
//! havocs of `Booking` run as one step of the model ("Havoc subsumption").
//! Whatever internal or JSON representation the report uses for havoc
//! findings, every havoc place must remain reported in the text report, in
//! SARIF `runs[0].results` (with stable fingerprints and per-place traces),
//! and in `anabasis.baseline.toml`.
//!
//! None of these tests reads `findings` in the JSON report or
//! `runs[0].properties.report` in SARIF.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{BIN, TempDir, copy_fixture};
use serde_json::Value;

const FIXTURE: &str = "havoc-places";
const BASELINE: &str = "anabasis.baseline.toml";
const FINGERPRINT: &str = "anabasisFinding/v1";
const ENTITY: &str = "Booking";
const USER_PROMISE: &str = "amount-never-negative";
const USER_RULE: &str = "promise/amount-never-negative";
const SUBSUMPTION_NOTE: &str = "run as one step of the model";

#[derive(Debug, Clone, Copy)]
struct Place {
    file: &'static str,
    line: u64,
    col: u64,
    function: &'static str,
    process: &'static str,
    /// 1-based rank among places with the same `(file, function)` in source order.
    rank: usize,
    /// Call site (`file`, `line`) when the havoc is reached through a call (`via`).
    via: Option<(&'static str, u64)>,
}

impl Place {
    fn at(self) -> String {
        format!("{}:{}:{}", self.file, self.line, self.col)
    }

    fn fingerprint(self, rule: &str) -> String {
        format!(
            "{rule} {ENTITY} {} {} opaque:{}",
            self.file, self.function, self.rank
        )
    }
}

/// Every havoc place in `tests/fixtures/havoc-places`, in source order:
/// - two places in `BookingsController.repair` (same function, ranks `:1` and `:2`),
/// - one nested write that also writes `status` and `amount` (`closeWithParent`),
/// - one havoc reached through a service call (`BookingsController.sync` -> `BookingsService.runSync`).
const PLACES: [Place; 4] = [
    Place {
        file: "src/bookings.controller.ts",
        line: 40,
        col: 11,
        function: "BookingsController.repair",
        process: "BookingsController.repair",
        rank: 1,
        via: None,
    },
    Place {
        file: "src/bookings.controller.ts",
        line: 41,
        col: 11,
        function: "BookingsController.repair",
        process: "BookingsController.repair",
        rank: 2,
        via: None,
    },
    Place {
        file: "src/bookings.controller.ts",
        line: 46,
        col: 12,
        function: "BookingsController.closeWithParent",
        process: "BookingsController.closeWithParent",
        rank: 1,
        via: None,
    },
    Place {
        file: "src/bookings.service.ts",
        line: 9,
        col: 12,
        function: "BookingsService.runSync",
        process: "BookingsController.sync",
        rank: 1,
        via: Some(("src/bookings.controller.ts", 35)),
    },
];

/// Every offending transition of `terminal-is-final` (sorted).
const TERMINAL_TRANSITIONS: [&str; 4] = [
    "CANCELLED -> DONE",
    "CANCELLED -> DRAFT",
    "DONE -> CANCELLED",
    "DONE -> DRAFT",
];

/// Every offending transition of `no-stale-transition` (sorted).
const STALE_TRANSITIONS: [&str; 6] = [
    "CANCELLED -> DONE",
    "CANCELLED -> DRAFT",
    "DONE -> CANCELLED",
    "DONE -> DRAFT",
    "DRAFT -> CANCELLED",
    "DRAFT -> DONE",
];

const VIOLATED_RULES: [&str; 4] = [
    USER_RULE,
    "terminal-is-final",
    "transition-is-guarded",
    "no-stale-transition",
];

/// Every SARIF `partialFingerprints["anabasisFinding/v1"]` string produced for
/// the fixture, written out verbatim and pinned across report-shape changes.
const EXPECTED_FINGERPRINTS: [&str; 16] = [
    "no-stale-transition Booking src/bookings.controller.ts BookingsController.closeWithParent opaque:1",
    "no-stale-transition Booking src/bookings.controller.ts BookingsController.repair opaque:1",
    "no-stale-transition Booking src/bookings.controller.ts BookingsController.repair opaque:2",
    "no-stale-transition Booking src/bookings.service.ts BookingsService.runSync opaque:1",
    "promise/amount-never-negative Booking src/bookings.controller.ts BookingsController.closeWithParent opaque:1",
    "promise/amount-never-negative Booking src/bookings.controller.ts BookingsController.repair opaque:1",
    "promise/amount-never-negative Booking src/bookings.controller.ts BookingsController.repair opaque:2",
    "promise/amount-never-negative Booking src/bookings.service.ts BookingsService.runSync opaque:1",
    "terminal-is-final Booking src/bookings.controller.ts BookingsController.closeWithParent opaque:1",
    "terminal-is-final Booking src/bookings.controller.ts BookingsController.repair opaque:1",
    "terminal-is-final Booking src/bookings.controller.ts BookingsController.repair opaque:2",
    "terminal-is-final Booking src/bookings.service.ts BookingsService.runSync opaque:1",
    "transition-is-guarded Booking src/bookings.controller.ts BookingsController.closeWithParent opaque:1",
    "transition-is-guarded Booking src/bookings.controller.ts BookingsController.repair opaque:1",
    "transition-is-guarded Booking src/bookings.controller.ts BookingsController.repair opaque:2",
    "transition-is-guarded Booking src/bookings.service.ts BookingsService.runSync opaque:1",
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BaselineKey {
    promise: String,
    entity: String,
    file: String,
    function: String,
    transition: Option<String>,
    opaque: bool,
}

fn copy_app(test: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new(&format!("havoc-places-{test}"));
    let app = dir.0.join("app");
    copy_fixture(FIXTURE, &app);
    (dir, app)
}

fn check(project: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("check")
        .arg(project)
        .args(args)
        .output()
        .expect("the binary runs")
}

fn exit_code(out: &Output) -> i32 {
    out.status.code().expect("an exit code")
}

fn check_text(project: &Path) -> (String, i32) {
    let out = check(project, &[]);
    let code = exit_code(&out);
    assert!(
        code == 0 || code == 1,
        "exit {code}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (
        String::from_utf8(out.stdout).expect("stdout is UTF-8"),
        code,
    )
}

fn check_json(project: &Path) -> (Value, i32) {
    let out = check(project, &["--format", "json"]);
    let code = exit_code(&out);
    assert!(
        code == 0 || code == 1,
        "exit {code}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    (json, code)
}

fn check_sarif(project: &Path) -> (Value, i32) {
    let out = check(project, &["--format", "sarif"]);
    let code = exit_code(&out);
    assert!(
        code == 0 || code == 1,
        "exit {code}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    (json, code)
}

fn update_baseline(project: &Path) -> toml::Table {
    let out = check(project, &["--update-baseline"]);
    assert_eq!(
        exit_code(&out),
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

fn write_baseline(project: &Path, table: &toml::Table) {
    let path = project.join(BASELINE);
    fs::write(&path, toml::to_string(table).expect("valid TOML")).expect("write baseline");
}

fn key_from_toml(entry: &toml::Value) -> BaselineKey {
    let field = |name: &str| {
        entry
            .get(name)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    BaselineKey {
        promise: field("promise").expect("promise"),
        entity: field("entity").expect("entity"),
        file: field("file").expect("file"),
        function: field("function").expect("function"),
        transition: field("transition"),
        opaque: entry
            .get("opaque")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false),
    }
}

fn key_from_json(entry: &Value) -> BaselineKey {
    let field = |name: &str| entry.get(name).and_then(Value::as_str).map(str::to_owned);
    BaselineKey {
        promise: field("promise").expect("promise"),
        entity: field("entity").expect("entity"),
        file: field("file").expect("file"),
        function: field("function").expect("function"),
        transition: field("transition"),
        opaque: entry
            .get("opaque")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

fn baseline_keys(table: &toml::Table) -> Vec<BaselineKey> {
    let mut keys: Vec<BaselineKey> = table
        .get("finding")
        .and_then(toml::Value::as_array)
        .map(|a| a.iter().map(key_from_toml).collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

/// The cross product of `PLACES` and each violated promise's findings, all opaque.
fn expected_baseline_keys() -> Vec<BaselineKey> {
    let mut out = Vec::new();
    for place in PLACES {
        for tr in TERMINAL_TRANSITIONS {
            out.push(BaselineKey {
                promise: "terminal-is-final".into(),
                entity: ENTITY.into(),
                file: place.file.into(),
                function: place.function.into(),
                transition: Some(tr.into()),
                opaque: true,
            });
        }
        out.push(BaselineKey {
            promise: "transition-is-guarded".into(),
            entity: ENTITY.into(),
            file: place.file.into(),
            function: place.function.into(),
            transition: None,
            opaque: true,
        });
        for tr in STALE_TRANSITIONS {
            out.push(BaselineKey {
                promise: "no-stale-transition".into(),
                entity: ENTITY.into(),
                file: place.file.into(),
                function: place.function.into(),
                transition: Some(tr.into()),
                opaque: true,
            });
        }
        out.push(BaselineKey {
            promise: USER_RULE.into(),
            entity: ENTITY.into(),
            file: place.file.into(),
            function: place.function.into(),
            transition: None,
            opaque: true,
        });
    }
    out.sort();
    out
}

fn sarif_errors(log: &Value) -> Vec<&Value> {
    log["runs"][0]["results"]
        .as_array()
        .expect("runs[0].results")
        .iter()
        .filter(|r| r["level"] == "error")
        .collect()
}

fn result_loc(result: &Value) -> (&str, u64, u64) {
    let phys = &result["locations"][0]["physicalLocation"];
    (
        phys["artifactLocation"]["uri"].as_str().expect("uri"),
        phys["region"]["startLine"].as_u64().expect("startLine"),
        phys["region"]["startColumn"].as_u64().expect("startColumn"),
    )
}

fn result_fingerprint(result: &Value) -> &str {
    result["partialFingerprints"][FINGERPRINT]
        .as_str()
        .expect("anabasisFinding/v1 fingerprint")
}

/// Validates a SARIF log against the official SARIF 2.1.0 schema.
fn assert_valid_sarif(log: &Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sarif-schema-2.1.0.json");
    let schema: Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("the SARIF schema")).expect("JSON");
    let validator = jsonschema::draft4::new(&schema).expect("the schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(log)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "invalid SARIF:\n{}", errors.join("\n"));
}

/// One finding block rendered in the text report: its 4-space header line and
/// the indented lines that follow it (the shown trace, if any).
#[derive(Debug)]
struct TextFinding {
    header: String,
    body: Vec<String>,
}

/// Extracts every 4-space finding block under `section_header` (a 2-space line
/// inside `block_start`, a 0-space block header).
fn parse_text_section(text: &str, block_start: &str, section_header: &str) -> Vec<TextFinding> {
    let mut lines = text.lines().skip_while(|l| !l.starts_with(block_start));
    assert!(
        lines.next().is_some(),
        "missing block `{block_start}` in:\n{text}"
    );
    let mut in_section = false;
    let mut out: Vec<TextFinding> = Vec::new();
    for line in lines {
        if !line.is_empty() && !line.starts_with(' ') {
            break;
        }
        let is_two_space = line.starts_with("  ") && !line.starts_with("   ");
        if is_two_space {
            if in_section {
                break;
            }
            if line.trim_end() == section_header {
                in_section = true;
            }
            continue;
        }
        if !in_section {
            continue;
        }
        if line.is_empty() {
            break;
        }
        if line.starts_with("    ") && !line.starts_with("     ") {
            out.push(TextFinding {
                header: line.trim().to_owned(),
                body: Vec::new(),
            });
        } else if let Some(last) = out.last_mut() {
            last.body.push(line.to_owned());
        }
    }
    assert!(
        in_section,
        "missing section `{section_header}` under `{block_start}` in:\n{text}"
    );
    out
}

/// Returns `(step_line, at_line)` for the last step in a text finding's trace.
fn last_text_step(finding: &TextFinding) -> (&str, &str) {
    let at_idx = finding
        .body
        .iter()
        .rposition(|l| l.trim_start().starts_with("at "))
        .unwrap_or_else(|| panic!("no `at` line in {:?}", finding.body));
    assert!(at_idx > 0, "no step line before `at` in {:?}", finding.body);
    (finding.body[at_idx - 1].trim(), finding.body[at_idx].trim())
}

/// The fixture must stay on the havoc-subsumption path for both the entity and
/// the user promise, and report every havoc place in `uncovered`.
#[test]
fn fixture_takes_the_havoc_subsumption_path() {
    let (_dir, app) = copy_app("subsumption");
    let (json, code) = check_json(&app);
    assert_eq!(code, 1);

    let entity = json["entities"]
        .as_array()
        .expect("entities")
        .iter()
        .find(|e| e["entity"] == ENTITY)
        .expect("Booking entity");
    let entity_notes = common::names(&entity["notes"]);
    assert!(
        entity_notes.iter().any(|n| n.contains(SUBSUMPTION_NOTE)),
        "Booking must take the havoc-subsumption path: {entity_notes:?}"
    );

    assert_eq!(
        common::verdict(&json, ENTITY, "terminal-is-final"),
        "violated"
    );
    assert_eq!(
        common::verdict(&json, ENTITY, "transition-is-guarded"),
        "violated"
    );
    assert_eq!(
        common::verdict(&json, ENTITY, "no-stale-transition"),
        "violated"
    );
    assert_eq!(common::verdict(&json, ENTITY, "no-dead-state"), "holds");
    assert_eq!(
        common::verdict(&json, ENTITY, "follows-transition-table"),
        "n/a"
    );

    let user = json["promises"]
        .as_array()
        .expect("promises")
        .iter()
        .find(|p| p["promise"] == USER_PROMISE)
        .expect("amount-never-negative promise");
    assert_eq!(user["entity"], ENTITY);
    assert_eq!(user["verdict"], "violated");
    let user_notes = common::names(&user["notes"]);
    assert!(
        user_notes.iter().any(|n| n.contains(SUBSUMPTION_NOTE)),
        "{USER_PROMISE} must take the havoc-subsumption path: {user_notes:?}"
    );

    let mut uncovered: Vec<String> = json["uncovered"]
        .as_array()
        .expect("uncovered")
        .iter()
        .map(|u| u["at"].as_str().expect("uncovered.at").to_owned())
        .collect();
    uncovered.sort();
    let mut expected_places: Vec<String> = PLACES.iter().map(|p| p.at()).collect();
    expected_places.sort();
    assert_eq!(uncovered, expected_places);
}

/// Every havoc place is printed in the text report under every violated
/// built-in promise (with all its offending transitions) and under the user
/// promise, with each shown trace ending at that place itself.
#[test]
fn every_havoc_place_appears_in_the_text_report() {
    let (_dir, app) = copy_app("text");
    let (text, code) = check_text(&app);
    assert_eq!(code, 1);

    // User promise: every havoc place appears with a trace ending at itself.
    let user_findings =
        parse_text_section(&text, &format!("{USER_PROMISE} on {ENTITY} "), "  violated");
    assert_eq!(user_findings.len(), PLACES.len(), "{user_findings:?}");
    for (finding, place) in user_findings.iter().zip(PLACES) {
        let at = place.at();
        assert_eq!(finding.header, at);
        let (step, step_at) = last_text_step(finding);
        assert!(
            step.contains(&format!("{} #1:", place.process)),
            "expected {} in `{step}`",
            place.process
        );
        assert_eq!(step_at, format!("at {at}"));
    }

    // terminal-is-final: every place lists all terminal transitions and ends at itself.
    let terminal_list = TERMINAL_TRANSITIONS.join(", ");
    let terminal_findings = parse_text_section(
        &text,
        &format!("{ENTITY} ("),
        "  terminal-is-final         violated",
    );
    assert_eq!(
        terminal_findings.len(),
        PLACES.len(),
        "{terminal_findings:?}"
    );
    for (finding, place) in terminal_findings.iter().zip(PLACES) {
        let at = place.at();
        assert_eq!(finding.header, format!("{at}  {terminal_list}"));
        let (step, step_at) = last_text_step(finding);
        assert!(
            step.contains(&format!("{} #1:", place.process)),
            "expected {} in `{step}`",
            place.process
        );
        assert_eq!(step_at, format!("at {at}"));
    }

    // transition-is-guarded: every place is reported as unguarded.
    let unguarded_findings = parse_text_section(
        &text,
        &format!("{ENTITY} ("),
        "  transition-is-guarded     violated",
    );
    assert_eq!(
        unguarded_findings.len(),
        PLACES.len(),
        "{unguarded_findings:?}"
    );
    for (finding, place) in unguarded_findings.iter().zip(PLACES) {
        let at = place.at();
        assert_eq!(
            finding.header,
            format!("{at}  constrains no status, and no lock taken before a tested read guards it")
        );
    }

    // no-stale-transition: every place lists all stale transitions and ends at itself.
    let stale_list = STALE_TRANSITIONS.join(", ");
    let stale_findings = parse_text_section(
        &text,
        &format!("{ENTITY} ("),
        "  no-stale-transition       violated",
    );
    assert_eq!(stale_findings.len(), PLACES.len(), "{stale_findings:?}");
    for (finding, place) in stale_findings.iter().zip(PLACES) {
        let at = place.at();
        assert_eq!(finding.header, format!("{at}  {stale_list}"));
        let (step, step_at) = last_text_step(finding);
        assert!(
            step.contains(&format!("{} #1:", place.process)),
            "expected {} in `{step}`",
            place.process
        );
        assert_eq!(step_at, format!("at {at}"));
    }
}

/// Every havoc place has exactly one SARIF `error` result per violated promise
/// at its own line, with the exact fingerprint, expected transitions, one
/// codeFlow per transition ending at that place's line (with its `via` stack
/// frame when reached through a call), and one "How A -> B happens:" block per
/// transition in the message.
#[test]
fn every_havoc_place_appears_in_sarif_with_exact_fingerprints_and_traces() {
    let (_dir, app) = copy_app("sarif");
    let (log, code) = check_sarif(&app);
    assert_eq!(code, 1);
    assert_valid_sarif(&log);

    let errors = sarif_errors(&log);
    assert_eq!(
        errors.len(),
        VIOLATED_RULES.len() * PLACES.len(),
        "one error result per (rule, place)"
    );

    // Pin the whole sorted set of fingerprints against the explicit strings.
    let mut actual_fps: Vec<&str> = errors.iter().map(|r| result_fingerprint(r)).collect();
    actual_fps.sort();
    assert_eq!(actual_fps, EXPECTED_FINGERPRINTS);

    for rule in VIOLATED_RULES {
        for place in PLACES {
            let matching: Vec<&&Value> = errors
                .iter()
                .filter(|r| {
                    let (uri, line, _) = result_loc(r);
                    r["ruleId"] == rule && uri == place.file && line == place.line
                })
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "expected exactly one `{rule}` result at {}:{}",
                place.file,
                place.line
            );
            let r = *matching[0];
            let (_, _, col) = result_loc(r);
            assert_eq!(col, place.col);
            assert_eq!(result_fingerprint(r), place.fingerprint(rule));

            let expected_transitions: Option<&[&str]> = match rule {
                "terminal-is-final" => Some(&TERMINAL_TRANSITIONS),
                "no-stale-transition" => Some(&STALE_TRANSITIONS),
                _ => None,
            };

            let msg = r["message"]["text"].as_str().expect("message.text");
            let assert_last_step = |flow: &Value| {
                let steps = flow["threadFlows"][0]["locations"]
                    .as_array()
                    .expect("threadFlow locations");
                let last = steps.last().expect("non-empty codeFlow");
                let phys = &last["location"]["physicalLocation"];
                assert_eq!(
                    phys["artifactLocation"]["uri"].as_str(),
                    Some(place.file),
                    "last step must be at place's file: {last}"
                );
                assert_eq!(
                    phys["region"]["startLine"].as_u64(),
                    Some(place.line),
                    "last step must be at place's own line: {last}"
                );
                assert_eq!(
                    phys["region"]["startColumn"].as_u64(),
                    Some(place.col),
                    "last step must be at place's own column: {last}"
                );
                let step_msg = last["location"]["message"]["text"]
                    .as_str()
                    .expect("step message");
                assert!(
                    step_msg.contains(&format!("{} #1:", place.process)),
                    "last step must name {}: `{step_msg}`",
                    place.process
                );
                match place.via {
                    Some((via_file, via_line)) => {
                        let frames = last["stack"]["frames"]
                            .as_array()
                            .expect("call-reached havoc has a stack frame");
                        assert_eq!(frames.len(), 1, "{frames:?}");
                        let fphys = &frames[0]["location"]["physicalLocation"];
                        assert_eq!(fphys["artifactLocation"]["uri"].as_str(), Some(via_file));
                        assert_eq!(fphys["region"]["startLine"].as_u64(), Some(via_line));
                    }
                    None => {
                        assert!(
                            last.get("stack").is_none(),
                            "direct havoc has no stack: {last}"
                        );
                    }
                }
            };

            if let Some(transitions) = expected_transitions {
                let got_transitions = common::names(&r["properties"]["finding"]["transitions"]);
                assert_eq!(got_transitions, transitions, "{rule} at {}", place.at());

                let flows = r["codeFlows"].as_array().expect("codeFlows");
                assert_eq!(flows.len(), transitions.len(), "{rule} at {}", place.at());
                for (flow, tr) in flows.iter().zip(transitions) {
                    assert_eq!(flow["message"]["text"].as_str(), Some(*tr));
                    assert_last_step(flow);
                    assert!(
                        msg.contains(&format!("How {tr} happens:")),
                        "missing `How {tr} happens:` in {rule} at {}:\n{msg}",
                        place.at()
                    );
                }
            } else if rule == USER_RULE {
                let flows = r["codeFlows"].as_array().expect("codeFlows");
                assert_eq!(flows.len(), 1);
                assert_last_step(&flows[0]);
                assert!(msg.contains("How it happens:"), "{msg}");
            } else {
                assert!(r.get("codeFlows").is_none(), "unguarded has no codeFlows");
            }
        }
    }
}

/// A statement that is both a nested-write havoc and a status write
/// (`BookingsController.closeWithParent`, line 46) reports both its own write's
/// transition (`CANCELLED -> DONE`, with its own write step) and the havoc
/// step's other transitions (`CANCELLED -> DRAFT`, `DONE -> CANCELLED`,
/// `DONE -> DRAFT`).
#[test]
fn nested_write_with_status_reports_both_own_write_and_havoc_transitions() {
    let (_dir, app) = copy_app("nested-write");
    let place = PLACES[2];
    assert_eq!(place.function, "BookingsController.closeWithParent");

    let (log, code) = check_sarif(&app);
    assert_eq!(code, 1);

    let r = sarif_errors(&log)
        .into_iter()
        .find(|r| {
            let (uri, line, _) = result_loc(r);
            r["ruleId"] == "terminal-is-final" && uri == place.file && line == place.line
        })
        .expect("terminal-is-final result for closeWithParent");

    assert_eq!(
        common::names(&r["properties"]["finding"]["transitions"]),
        TERMINAL_TRANSITIONS
    );
    let flows = r["codeFlows"].as_array().expect("codeFlows");
    let by_transition: BTreeMap<&str, &str> = flows
        .iter()
        .map(|f| {
            let title = f["message"]["text"].as_str().expect("flow title");
            let last_msg = f["threadFlows"][0]["locations"]
                .as_array()
                .expect("locations")
                .last()
                .expect("last step")["location"]["message"]["text"]
                .as_str()
                .expect("step text");
            (title, last_msg)
        })
        .collect();

    assert!(
        by_transition["CANCELLED -> DONE"].contains("writes CANCELLED -> DONE (committed)"),
        "own write trace expected for CANCELLED -> DONE, got: {:?}",
        by_transition["CANCELLED -> DONE"]
    );
    for havoc_tr in ["CANCELLED -> DRAFT", "DONE -> CANCELLED", "DONE -> DRAFT"] {
        assert!(
            by_transition[havoc_tr].contains("runs code anabasis cannot follow"),
            "havoc trace expected for {havoc_tr}, got: {:?}",
            by_transition[havoc_tr]
        );
    }

    let (text, text_code) = check_text(&app);
    assert_eq!(text_code, 1);
    let terminal_findings = parse_text_section(
        &text,
        &format!("{ENTITY} ("),
        "  terminal-is-final         violated",
    );
    let nested = terminal_findings
        .iter()
        .find(|f| f.header.starts_with(&place.at()))
        .expect("closeWithParent in text report");
    let (last_step, last_at) = last_text_step(nested);
    assert!(
        last_step.contains("writes CANCELLED -> DONE (committed)"),
        "expected own write in text trace, got `{last_step}`"
    );
    assert_eq!(last_at, format!("at {}", place.at()));
}

/// `--update-baseline` writes exactly one `opaque = true` entry per
/// `(place, transition)` for transition promises and one per `place` for
/// `transition-is-guarded` and the user promise. Checking against it exits 0,
/// counts all entries as `known` with 0 `new` and 0 `stale`, and marks every
/// SARIF `error` result `unchanged` with an external suppression.
#[test]
fn baseline_names_every_havoc_finding_and_accepts_all_of_them() {
    let (_dir, app) = copy_app("baseline-all");
    let baseline = update_baseline(&app);
    assert_eq!(
        baseline.get("baseline").and_then(toml::Value::as_integer),
        Some(1)
    );

    let expected = expected_baseline_keys();
    assert_eq!(baseline_keys(&baseline), expected);

    let (json, code) = check_json(&app);
    assert_eq!(code, 0, "{json}");
    assert_eq!(json["baseline"]["file"], BASELINE);
    assert_eq!(json["baseline"]["known"], expected.len());
    assert_eq!(json["baseline"]["new"], 0);
    assert_eq!(
        json["baseline"]["stale"]
            .as_array()
            .expect("baseline.stale")
            .len(),
        0
    );

    let (log, sarif_code) = check_sarif(&app);
    assert_eq!(sarif_code, 0);
    assert_valid_sarif(&log);
    let errors = sarif_errors(&log);
    assert_eq!(errors.len(), VIOLATED_RULES.len() * PLACES.len());
    for r in errors {
        assert_eq!(r["baselineState"], "unchanged", "{r}");
        assert_eq!(r["suppressions"][0]["kind"], "external", "{r}");
    }
}

/// Deleting one baseline entry for one place and one transition makes `check`
/// exit 1 with `new == 1`, and marks ONLY that place's SARIF result for that
/// promise as `new`; every other SARIF result stays `unchanged`.
#[test]
fn deleting_one_baseline_entry_marks_only_that_place_and_promise_new() {
    let (_dir, app) = copy_app("delete-one");
    let mut baseline = update_baseline(&app);
    let total = expected_baseline_keys().len();
    let target = PLACES[3]; // BookingsService.runSync, line 9

    let findings = baseline["finding"].as_array_mut().expect("finding array");
    let pos = findings
        .iter()
        .position(|e| {
            key_from_toml(e)
                == BaselineKey {
                    promise: "terminal-is-final".into(),
                    entity: ENTITY.into(),
                    file: target.file.into(),
                    function: target.function.into(),
                    transition: Some("DONE -> DRAFT".into()),
                    opaque: true,
                }
        })
        .expect("target entry exists");
    findings.remove(pos);
    write_baseline(&app, &baseline);

    let (json, code) = check_json(&app);
    assert_eq!(code, 1);
    assert_eq!(json["baseline"]["known"], total - 1);
    assert_eq!(json["baseline"]["new"], 1);
    assert_eq!(
        json["baseline"]["stale"]
            .as_array()
            .expect("baseline.stale")
            .len(),
        0
    );

    let (log, sarif_code) = check_sarif(&app);
    assert_eq!(sarif_code, 1);
    let errors = sarif_errors(&log);
    let new_results: Vec<&Value> = errors
        .iter()
        .copied()
        .filter(|r| r["baselineState"] == "new")
        .collect();
    assert_eq!(new_results.len(), 1, "{new_results:?}");
    assert_eq!(new_results[0]["ruleId"], "terminal-is-final");
    assert_eq!(
        result_loc(new_results[0]),
        (target.file, target.line, target.col)
    );
    assert!(new_results[0].get("suppressions").is_none());

    let unchanged: Vec<&Value> = errors
        .iter()
        .copied()
        .filter(|r| r["baselineState"] == "unchanged")
        .collect();
    assert_eq!(unchanged.len(), errors.len() - 1);
    for r in unchanged {
        assert_eq!(r["suppressions"][0]["kind"], "external", "{r}");
    }
}

/// When two havoc places share a named function (`BookingsController.repair`,
/// lines 40 and 41), deleting one of their two identical baseline entries leaves
/// the first place (`:1`, line 40) `unchanged` and makes the second place in
/// source order (`:2`, line 41) `new`.
#[test]
fn deleting_one_of_two_same_function_entries_marks_the_second_place_new() {
    let (_dir, app) = copy_app("same-function-rank");
    let mut baseline = update_baseline(&app);
    let total = expected_baseline_keys().len();
    let first = PLACES[0];
    let second = PLACES[1];
    assert_eq!(first.function, second.function);
    assert!(first.line < second.line);

    let target_key = BaselineKey {
        promise: "terminal-is-final".into(),
        entity: ENTITY.into(),
        file: first.file.into(),
        function: first.function.into(),
        transition: Some("DONE -> DRAFT".into()),
        opaque: true,
    };
    let findings = baseline["finding"].as_array_mut().expect("finding array");
    let matches = findings
        .iter()
        .filter(|e| key_from_toml(e) == target_key)
        .count();
    assert_eq!(matches, 2, "two same-named entries before deletion");
    let pos = findings
        .iter()
        .position(|e| key_from_toml(e) == target_key)
        .expect("entry exists");
    findings.remove(pos);
    write_baseline(&app, &baseline);

    let (json, code) = check_json(&app);
    assert_eq!(code, 1);
    assert_eq!(json["baseline"]["known"], total - 1);
    assert_eq!(json["baseline"]["new"], 1);
    assert_eq!(
        json["baseline"]["stale"]
            .as_array()
            .expect("baseline.stale")
            .len(),
        0
    );

    let (log, sarif_code) = check_sarif(&app);
    assert_eq!(sarif_code, 1);
    let errors = sarif_errors(&log);
    let new_results: Vec<&Value> = errors
        .iter()
        .copied()
        .filter(|r| r["baselineState"] == "new")
        .collect();
    assert_eq!(new_results.len(), 1, "{new_results:?}");
    assert_eq!(new_results[0]["ruleId"], "terminal-is-final");
    assert_eq!(
        result_loc(new_results[0]),
        (second.file, second.line, second.col)
    );
    assert_eq!(
        result_fingerprint(new_results[0]),
        second.fingerprint("terminal-is-final")
    );

    let first_result = errors
        .iter()
        .find(|r| {
            r["ruleId"] == "terminal-is-final"
                && result_loc(r) == (first.file, first.line, first.col)
        })
        .expect("first place result");
    assert_eq!(first_result["baselineState"], "unchanged");
    assert_eq!(first_result["suppressions"][0]["kind"], "external");
}

/// An entry without `opaque = true` does not accept a finding at a havoc:
/// the havoc finding becomes `new` (exit 1) and the non-opaque entry is
/// reported as `stale`.
#[test]
fn entry_without_opaque_does_not_accept_a_havoc_finding() {
    let (_dir, app) = copy_app("no-opaque");
    let mut baseline = update_baseline(&app);
    let total = expected_baseline_keys().len();
    let target = PLACES[3]; // BookingsService.runSync

    let findings = baseline["finding"].as_array_mut().expect("finding array");
    let entry = findings
        .iter_mut()
        .find(|e| {
            key_from_toml(e)
                == BaselineKey {
                    promise: USER_RULE.into(),
                    entity: ENTITY.into(),
                    file: target.file.into(),
                    function: target.function.into(),
                    transition: None,
                    opaque: true,
                }
        })
        .expect("user promise entry for runSync");
    entry.as_table_mut().expect("a table").remove("opaque");
    write_baseline(&app, &baseline);

    let (json, code) = check_json(&app);
    assert_eq!(code, 1);
    assert_eq!(json["baseline"]["known"], total - 1);
    assert_eq!(json["baseline"]["new"], 1);
    let stale: Vec<BaselineKey> = json["baseline"]["stale"]
        .as_array()
        .expect("baseline.stale")
        .iter()
        .map(key_from_json)
        .collect();
    assert_eq!(
        stale,
        vec![BaselineKey {
            promise: USER_RULE.into(),
            entity: ENTITY.into(),
            file: target.file.into(),
            function: target.function.into(),
            transition: None,
            opaque: false,
        }]
    );

    let (log, sarif_code) = check_sarif(&app);
    assert_eq!(sarif_code, 1);
    let new_results: Vec<&Value> = sarif_errors(&log)
        .into_iter()
        .filter(|r| r["baselineState"] == "new")
        .collect();
    assert_eq!(new_results.len(), 1);
    assert_eq!(new_results[0]["ruleId"], USER_RULE);
    assert_eq!(
        result_loc(new_results[0]),
        (target.file, target.line, target.col)
    );
}

/// A baseline entry that no finding matches is reported as no longer found
/// (in JSON `baseline.stale`, text output, and SARIF notifications) and does
/// not fail the check.
#[test]
fn stale_entry_is_reported_and_does_not_fail() {
    let (_dir, app) = copy_app("stale");
    let mut baseline = update_baseline(&app);
    let total = expected_baseline_keys().len();

    let mut extra = toml::Table::new();
    extra.insert("promise".into(), "terminal-is-final".into());
    extra.insert("entity".into(), ENTITY.into());
    extra.insert("file".into(), "src/bookings.service.ts".into());
    extra.insert("function".into(), "BookingsService.removed".into());
    extra.insert("transition".into(), "DONE -> DRAFT".into());
    extra.insert("opaque".into(), true.into());
    baseline["finding"]
        .as_array_mut()
        .expect("finding array")
        .push(toml::Value::Table(extra));
    write_baseline(&app, &baseline);

    let (json, code) = check_json(&app);
    assert_eq!(code, 0, "{json}");
    assert_eq!(json["baseline"]["known"], total);
    assert_eq!(json["baseline"]["new"], 0);
    let stale: Vec<BaselineKey> = json["baseline"]["stale"]
        .as_array()
        .expect("baseline.stale")
        .iter()
        .map(key_from_json)
        .collect();
    assert_eq!(
        stale,
        vec![BaselineKey {
            promise: "terminal-is-final".into(),
            entity: ENTITY.into(),
            file: "src/bookings.service.ts".into(),
            function: "BookingsService.removed".into(),
            transition: Some("DONE -> DRAFT".into()),
            opaque: true,
        }]
    );

    let (text, text_code) = check_text(&app);
    assert_eq!(text_code, 0);
    assert!(
        text.contains("no longer found") && text.contains("BookingsService.removed"),
        "expected stale line in text report:\n{text}"
    );

    let (log, sarif_code) = check_sarif(&app);
    assert_eq!(sarif_code, 0);
    let notifications = log["runs"][0]["invocations"][0]["toolExecutionNotifications"]
        .as_array()
        .expect("toolExecutionNotifications");
    assert!(
        notifications.iter().any(|n| {
            n["message"]["text"].as_str().is_some_and(|m| {
                m.contains("no longer found") && m.contains("BookingsService.removed")
            })
        }),
        "expected stale notification in SARIF: {notifications:?}"
    );
}

/// SARIF fingerprints do not depend on whether `anabasis.baseline.toml` exists.
#[test]
fn sarif_fingerprints_do_not_depend_on_a_baseline() {
    let (_dir, app) = copy_app("fingerprints-baseline-independent");
    let collect = |log: &Value| -> Vec<(String, String, u64, u64, String)> {
        let mut out: Vec<_> = sarif_errors(log)
            .into_iter()
            .map(|r| {
                let (uri, line, col) = result_loc(r);
                (
                    r["ruleId"].as_str().expect("ruleId").to_owned(),
                    uri.to_owned(),
                    line,
                    col,
                    result_fingerprint(r).to_owned(),
                )
            })
            .collect();
        out.sort();
        out
    };

    let (without, code_without) = check_sarif(&app);
    assert_eq!(code_without, 1);
    assert!(!app.join(BASELINE).exists());

    update_baseline(&app);

    let (with, code_with) = check_sarif(&app);
    assert_eq!(code_with, 0);

    assert_eq!(collect(&without), collect(&with));
}
