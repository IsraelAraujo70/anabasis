//! `check --format sarif` (#18): on every corpus project the log is valid
//! SARIF 2.1.0 (the official schema, in `tests/fixtures`), and nothing the
//! report holds is missing from it: every violation is a result at its line,
//! with every counterexample step, every not-covered entry a warning, every
//! note a notification, and the JSON report itself in the run's properties.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anabasis_corpus::{cases_dir, load};
use common::{BIN, TempDir, copy_fixture};
use serde_json::{Value, json};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository")
}

fn schema() -> &'static jsonschema::Validator {
    static VALIDATOR: OnceLock<jsonschema::Validator> = OnceLock::new();
    VALIDATOR.get_or_init(|| {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sarif-schema-2.1.0.json");
        let text = std::fs::read_to_string(&path).expect("the SARIF schema");
        let schema: Value = serde_json::from_str(&text).expect("the schema is JSON");
        jsonschema::draft4::new(&schema).expect("the schema compiles")
    })
}

/// Why `log` is not valid SARIF 2.1.0, one line per error.
fn invalid(log: &Value) -> Vec<String> {
    schema()
        .iter_errors(log)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect()
}

/// `check <dir> --format <format>`: stdout as JSON and the exit code.
fn check(dir: &Path, format: &str) -> (Value, i32) {
    let out = Command::new(BIN)
        .arg("check")
        .arg(dir)
        .args(["--format", format])
        .output()
        .expect("the binary runs");
    let code = out.status.code().expect("an exit code");
    assert!(
        code == 0 || code == 1,
        "{}: exit {code}\n{}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{}: stdout is not JSON: {e}", dir.display()));
    (json, code)
}

/// `file:line:column` as the report writes a location.
fn split(at: &Value) -> (String, u64, u64) {
    let at = at.as_str().expect("a location is a string");
    let mut parts = at.rsplitn(3, ':');
    let column = parts.next().and_then(|c| c.parse().ok()).expect("a column");
    let line = parts.next().and_then(|l| l.parse().ok()).expect("a line");
    (parts.next().expect("a file").to_owned(), line, column)
}

/// Whether the SARIF location `loc` points at the report's `at`.
fn points_at(loc: &Value, prefix: &str, at: &Value) -> bool {
    let (file, line, column) = split(at);
    let p = &loc["physicalLocation"];
    p["artifactLocation"]["uri"] == format!("{prefix}{file}").replace(' ', "%20")
        && p["artifactLocation"]["uriBaseId"] == "SRCROOT"
        && p["region"]["startLine"] == line
        && p["region"]["startColumn"] == column.max(1)
}

/// Every step of `trace` is, in order, a step of `flow`, at its place (a
/// step with no place, at `anchor`: code scanning needs one), with its text,
/// and the step's call path as its stack.
fn flow_has(flow: &Value, prefix: &str, trace: &Value, anchor: &Value) -> bool {
    let steps = flow["threadFlows"][0]["locations"]
        .as_array()
        .expect("thread flow locations");
    let trace = trace.as_array().expect("a trace");
    steps.len() == trace.len()
        && steps.iter().zip(trace).all(|(s, t)| {
            let via: Vec<&Value> = t["via"]
                .as_array()
                .map(|v| v.iter().rev().collect())
                .unwrap_or_default();
            let frames: Vec<&Value> = s["stack"]["frames"]
                .as_array()
                .map(|f| f.iter().map(|f| &f["location"]).collect())
                .unwrap_or_default();
            let at = if split(&t["at"]).1 == 0 {
                anchor
            } else {
                &t["at"]
            };
            points_at(&s["location"], prefix, at)
                && s["location"]["message"]["text"]
                    .as_str()
                    .is_some_and(|m| m.ends_with(t["what"].as_str().expect("what")))
                && via.len() == frames.len()
                && via
                    .iter()
                    .zip(&frames)
                    .all(|(v, f)| points_at(f, prefix, v))
        })
}

/// The message of `result` carries every note of its entity or promise.
fn notes_in_message(result: &Value, notes: &Value, name: &str) {
    let text = result["message"]["text"].as_str().expect("a message");
    for n in notes.as_array().unwrap_or(&vec![]) {
        let n = n.as_str().expect("a note");
        assert!(
            text.contains(n),
            "{name}: note missing from the message: {n}\n{text}"
        );
    }
}

/// Whether the message of `result` tells every step of `trace`.
fn message_has(result: &Value, trace: &Value) -> bool {
    let text = result["message"]["text"].as_str().expect("a message");
    trace
        .as_array()
        .expect("a trace")
        .iter()
        .all(|t| text.contains(t["what"].as_str().expect("what")))
}

/// Rebinds the last step of a havoc group's shared trace to `place`.
fn rebind_json_trace(trace: &Value, place: &Value) -> Value {
    let mut trace = trace.clone();
    if let Some(last) = trace.as_array_mut().and_then(|a| a.last_mut()) {
        last["at"] = place["at"].clone();
        last["process"] = place["process"].clone();
        match place.get("via") {
            Some(via) => last["via"] = via.clone(),
            None => {
                if let Some(obj) = last.as_object_mut() {
                    obj.remove("via");
                }
            }
        }
    }
    trace
}

/// Everything the report holds that the text report shows is in `log`, and
/// the log has no result the report does not explain. `prefix` is the
/// project's directory relative to the root the log's paths start from.
fn complete(log: &Value, prefix: &str, name: &str) {
    let run = &log["runs"][0];
    let report = &run["properties"]["report"];
    assert_eq!(
        report["check"],
        common::documented_version("check"),
        "{name}"
    );
    let results = run["results"].as_array().expect("results");
    let mut explained = vec![false; results.len()];
    let mut find = |rule: &str, at: &Value, extra: &dyn Fn(&Value) -> bool| {
        let i = results
            .iter()
            .enumerate()
            .position(|(i, r)| {
                !explained[i]
                    && r["ruleId"] == rule
                    && points_at(&r["locations"][0], prefix, at)
                    && extra(r)
            })
            .unwrap_or_else(|| panic!("{name}: no result for {rule} at {at}"));
        explained[i] = true;
        results[i].clone()
    };
    for e in report["entities"].as_array().expect("entities") {
        for p in e["promises"].as_array().expect("promises") {
            let rule = p["promise"].as_str().expect("promise");
            for f in p["findings"].as_array().unwrap_or(&vec![]) {
                if f["kind"] == "havoc" {
                    let transitions = f["transitions"].as_array().expect("transitions");
                    for place in f["places"].as_array().expect("places") {
                        let r = find(rule, &place["at"], &|r| {
                            r["properties"]["entity"] == e["entity"]
                        });
                        assert_eq!(r["level"], "error", "{name}");
                        notes_in_message(&r, &e["notes"], name);
                        let flows = r["codeFlows"].as_array().expect("code flows");
                        assert_eq!(flows.len(), transitions.len(), "{name}: {r}");
                        for (flow, t) in flows.iter().zip(transitions) {
                            let title = format!(
                                "{} -> {}",
                                t["from"].as_str().expect("from"),
                                t["to"].as_str().expect("to")
                            );
                            let trace = rebind_json_trace(&t["trace"], place);
                            assert_eq!(flow["message"]["text"], title, "{name}");
                            assert!(
                                flow_has(flow, prefix, &trace, e.get("at").unwrap_or(&place["at"])),
                                "{name}: {flow}"
                            );
                            assert!(message_has(&r, &trace), "{name}: {r}");
                            let text = r["message"]["text"].as_str().expect("a message");
                            assert!(text.contains(&title), "{name}: {text}");
                        }
                    }
                    continue;
                }
                let r = find(rule, &f["at"], &|r| {
                    r["properties"]["entity"] == e["entity"]
                });
                assert_eq!(r["level"], "error", "{name}");
                notes_in_message(&r, &e["notes"], name);
                if f["kind"] == "write" {
                    let transitions = f["transitions"].as_array().expect("transitions");
                    let flows = r["codeFlows"].as_array().expect("code flows");
                    assert_eq!(flows.len(), transitions.len(), "{name}: {r}");
                    for (flow, t) in flows.iter().zip(transitions) {
                        let title = format!(
                            "{} -> {}",
                            t["from"].as_str().expect("from"),
                            t["to"].as_str().expect("to")
                        );
                        assert_eq!(flow["message"]["text"], title, "{name}");
                        assert!(
                            flow_has(flow, prefix, &t["trace"], e.get("at").unwrap_or(&f["at"])),
                            "{name}: {flow}"
                        );
                        assert!(message_has(&r, &t["trace"]), "{name}: {r}");
                        let text = r["message"]["text"].as_str().expect("a message");
                        assert!(text.contains(&title), "{name}: {text}");
                    }
                }
                if f["kind"] == "state" {
                    let text = r["message"]["text"].as_str().expect("a message");
                    assert!(text.contains(f["state"].as_str().expect("state")), "{text}");
                }
            }
        }
    }
    for p in report["promises"].as_array().unwrap_or(&vec![]) {
        let rule = format!("promise/{}", p["promise"].as_str().expect("promise"));
        for f in p["findings"].as_array().unwrap_or(&vec![]) {
            if let Some(places) = f.get("places").and_then(Value::as_array) {
                for place in places {
                    let r = find(&rule, &place["at"], &|_| true);
                    assert_eq!(r["level"], "error", "{name}");
                    notes_in_message(&r, &p["notes"], name);
                    assert!(
                        points_at(&r["relatedLocations"][0], prefix, &p["at"]),
                        "{r}"
                    );
                    let trace = rebind_json_trace(&f["trace"], place);
                    assert!(
                        flow_has(&r["codeFlows"][0], prefix, &trace, &p["at"]),
                        "{r}"
                    );
                    assert!(message_has(&r, &trace), "{name}: {r}");
                }
                continue;
            }
            let r = find(&rule, &f["at"], &|_| true);
            assert_eq!(r["level"], "error", "{name}");
            notes_in_message(&r, &p["notes"], name);
            assert!(
                points_at(&r["relatedLocations"][0], prefix, &p["at"]),
                "{r}"
            );
            assert!(
                flow_has(&r["codeFlows"][0], prefix, &f["trace"], &p["at"]),
                "{r}"
            );
            assert!(message_has(&r, &f["trace"]), "{name}: {r}");
        }
    }
    // Every note of an entity or a promise is also a `note` result at it,
    // so code scanning shows it when every promise holds.
    for (group, at) in [("entities", "at"), ("promises", "at")] {
        for x in report[group].as_array().unwrap_or(&vec![]) {
            let mut notes: Vec<String> = x["notes"]
                .as_array()
                .map(|n| {
                    n.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            // A declared scope (#102) is a caveat on every verdict: its
            // counts and each entry point it left out.
            if let Some(scope) = x.get("scope") {
                notes.push(format!(
                    "the verdicts are for the {} entry point(s) in scope; {} are out of scope",
                    scope["in_scope"], scope["out_of_scope"]
                ));
                for e in scope["excluded"].as_array().expect("excluded") {
                    notes.push(format!(": {} (", e["process"].as_str().expect("process")));
                }
            }
            if notes.is_empty() {
                continue;
            }
            // All of them in one result: code scanning folds results with
            // the same rule on the same line into one alert.
            let r = find("caveat", &x[at], &|r| {
                r["message"]["text"]
                    .as_str()
                    .is_some_and(|m| notes.iter().all(|n| m.contains(n.as_str())))
            });
            assert_eq!(r["level"], "note", "{name}");
        }
    }
    for u in report["uncovered"].as_array().expect("uncovered") {
        let r = find("not-covered", &u["at"], &|r| {
            r["message"]["text"]
                .as_str()
                .is_some_and(|m| m.contains(u["why"].as_str().expect("why")))
        });
        assert_eq!(r["level"], "warning", "{name}");
    }
    for a in report["assumptions"].as_array().unwrap_or(&vec![]) {
        let r = find("assumption", &a["at"], &|r| {
            r["message"]["text"]
                .as_str()
                .is_some_and(|m| m.contains(a["why"].as_str().expect("why")))
        });
        assert_eq!(r["level"], "note", "{name}");
    }
    let unexplained: Vec<&Value> = results
        .iter()
        .zip(&explained)
        .filter(|(_, e)| !**e)
        .map(|(r, _)| r)
        .collect();
    assert!(
        unexplained.is_empty(),
        "{name}: results the report does not hold: {unexplained:?}"
    );

    let notifications: Vec<&str> = run["invocations"][0]["toolExecutionNotifications"]
        .as_array()
        .expect("notifications")
        .iter()
        .map(|n| n["message"]["text"].as_str().expect("a message"))
        .collect();
    let mut notes: Vec<String> = Vec::new();
    for n in report["notes"].as_array().unwrap_or(&vec![]) {
        notes.push(n.as_str().expect("a note").to_owned());
    }
    for group in ["entities", "promises"] {
        for x in report[group].as_array().unwrap_or(&vec![]) {
            for n in x["notes"].as_array().unwrap_or(&vec![]) {
                notes.push(n.as_str().expect("a note").to_owned());
            }
        }
    }
    for note in notes {
        assert!(
            notifications.iter().any(|n| n.ends_with(&note)),
            "{name}: note missing from the notifications: {note}"
        );
    }

    // Every result's file is where the log says, from the root.
    let root = run["originalUriBaseIds"]["SRCROOT"]["uri"]
        .as_str()
        .expect("SRCROOT");
    let root = PathBuf::from(root.strip_prefix("file://").expect("a file URI"));
    for r in results {
        let uri = r["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]
            .as_str()
            .expect("a result has a file");
        let path = root.join(uri.replace("%20", " "));
        assert!(path.is_file(), "{name}: {} is not a file", path.display());
    }
}

#[test]
fn every_corpus_log_is_valid_sarif_and_holds_the_whole_report() {
    // Paths start at the git repository's root, as git itself sees it; a
    // copy of the sources without `.git` (a remote runner) has none, and
    // its paths start at each project.
    let top = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(repo())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            PathBuf::from(String::from_utf8_lossy(&o.stdout).trim())
                .canonicalize()
                .expect("the repository root")
        });
    let projects = load(&cases_dir()).unwrap_or_else(|e| panic!("{e}"));
    let mut violated = 0;
    for project in &projects {
        let name = project.id();
        let dir = project.dir.canonicalize().expect("the project");
        let (log, code) = check(&dir, "sarif");
        let errors = invalid(&log);
        assert!(
            errors.is_empty(),
            "{name}: not valid SARIF 2.1.0:\n{}",
            errors.join("\n")
        );
        assert_eq!(log["version"], "2.1.0");
        let report = &log["runs"][0]["properties"]["report"];
        let any_violated = report.to_string().contains("\"verdict\":\"violated\"");
        assert_eq!(code, i32::from(any_violated), "{name}: exit code");
        violated += usize::from(any_violated);
        let prefix = match &top {
            Some(top) => format!(
                "{}/",
                dir.strip_prefix(top)
                    .expect("inside the repository")
                    .display()
            ),
            None => String::new(),
        };
        complete(&log, &prefix, &name);
    }
    assert!(
        violated >= 9,
        "every buggy twin has a violation; saw {violated}"
    );
}

#[test]
fn the_report_in_the_log_is_the_json_report() {
    let dir = repo().join("corpus/cases/09-wallet-close-deposit/buggy");
    let (log, _) = check(&dir, "sarif");
    let (json, _) = check(&dir, "json");
    let strip = |mut v: Value| {
        fn walk(v: &mut Value) {
            match v {
                Value::Object(m) => {
                    m.remove("seconds");
                    m.values_mut().for_each(walk);
                }
                Value::Array(a) => a.iter_mut().for_each(walk),
                _ => {}
            }
        }
        walk(&mut v);
        v
    };
    assert_eq!(
        strip(log["runs"][0]["properties"]["report"].clone()),
        strip(json)
    );
}

/// A copy of `fixtures/sarif-no-create` (nothing creates Invoice, and
/// `send` is unguarded: a counterexample that starts with the row already
/// there, and an entity note) at `<tmp>/<sub>`.
fn no_create(dir: &TempDir, sub: &str) -> PathBuf {
    let app = dir.0.join(sub);
    copy_fixture("sarif-no-create", &app);
    app.canonicalize().expect("the copy")
}

#[test]
fn outside_a_repository_paths_start_at_the_project_and_the_log_says_so() {
    let dir = TempDir::new("sarif-outside");
    let app = no_create(&dir, "app");
    let (log, code) = check(&app, "sarif");
    assert_eq!(code, 1);
    assert!(invalid(&log).is_empty(), "{:?}", invalid(&log));
    complete(&log, "", "sarif-no-create");
    let text = log.to_string();
    assert!(
        text.contains("\"1. (start): the Invoice row exists with status VOID\""),
        "{text}"
    );
    assert!(text.contains("in no git repository"), "{text}");
    let uris: Vec<&Value> = log["runs"][0]["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| &r["locations"][0]["physicalLocation"]["artifactLocation"]["uri"])
        .collect();
    assert!(
        uris.contains(&&json!("src/invoices.controller.ts")),
        "{uris:?}"
    );
}

#[test]
fn inside_a_repository_paths_start_at_its_root_percent_encoded() {
    let dir = TempDir::new("sarif-repo");
    let app = no_create(&dir, "my app");
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir.0)
        .status()
        .expect("git runs");
    assert!(git.success());
    let (log, _) = check(&app, "sarif");
    assert!(invalid(&log).is_empty(), "{:?}", invalid(&log));
    complete(&log, "my app/", "sarif-no-create in a repository");
    let text = log.to_string();
    assert!(
        text.contains("\"my%20app/src/invoices.controller.ts\""),
        "{text}"
    );
    assert!(!text.contains("in no git repository"), "{text}");
}

#[test]
fn sarif_refuses_a_partial_check() {
    let out = Command::new(BIN)
        .arg("check")
        .arg(repo().join("corpus/cases/02-order-ship-cancel/buggy"))
        .args(["--changed", "HEAD", "--format", "sarif"])
        .output()
        .expect("the binary runs");
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("close their alerts"));
}

/// The schema check is not vacuous: logs broken in ways a reader would
/// trip on are rejected.
#[test]
fn the_schema_rejects_a_broken_log() {
    let dir = repo().join("corpus/cases/02-order-ship-cancel/buggy");
    let (log, _) = check(&dir, "sarif");
    assert!(invalid(&log).is_empty());
    type Break = (&'static str, fn(&mut Value));
    let breaks: [Break; 4] = [
        ("no version", |l| {
            l.as_object_mut().expect("an object").remove("version");
        }),
        ("a line 0", |l| {
            l["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"]["startLine"] =
                json!(0)
        }),
        ("a result without a message", |l| {
            l["runs"][0]["results"][0]
                .as_object_mut()
                .expect("an object")
                .remove("message");
        }),
        ("an unknown level", |l| {
            l["runs"][0]["results"][0]["level"] = json!("fatal")
        }),
    ];
    for (what, f) in breaks {
        let mut broken = log.clone();
        f(&mut broken);
        assert!(
            !invalid(&broken).is_empty(),
            "the schema accepts a log with {what}"
        );
    }
}
