//! `check --format sarif`: the report as a SARIF 2.1.0 log, so code scanning
//! shows each violation on its TypeScript line. `docs/formats.md` says how
//! each part of the report maps to it.
//!
//! Nothing the text report shows may be missing here: every violation and
//! not-covered entry is a result, every note a notification, and the whole
//! JSON report (verdicts that hold, slice sizes, unchanged entities) rides in
//! the run's `properties`.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};

use super::report::{Mark, PlaceFinding, Promise, Report, ScopeReport, Step};
use crate::baseline::TOP_LEVEL;
use crate::ir::Loc;

/// The `partialFingerprints` key of a finding's line-free name, so code
/// scanning keeps tracking an alert when its line moves.
const FINGERPRINT: &str = "anabasisFinding/v1";

const SCHEMA: &str =
    "https://docs.oasis-open.org/sarif/sarif/v2.1.0/errata01/os/schemas/sarif-schema-2.1.0.json";
/// The base id paths are relative to; `originalUriBaseIds` says where it is.
const ROOT: &str = "SRCROOT";
const NOT_COVERED: &str = "not-covered";
/// A note on an entity or a user promise: a `note` result at the entity's
/// status field or the promise, so code scanning shows it even when every
/// promise holds.
const CAVEAT: &str = "caveat";
/// A declared `[trust]` assumption relied on while extracting the model.
const ASSUMPTION: &str = "assumption";
const HELP: &str =
    "https://github.com/IsraelAraujo70/anabasis/blob/main/corpus/README.md#the-promises";

/// Where the paths of the log start: the root of the git repository holding
/// the project, or the project itself when there is none.
#[derive(Debug, Clone)]
pub struct Root {
    /// `file://` URI of the root, ending in `/`.
    pub uri: String,
    /// The project's directory relative to the root, percent-encoded,
    /// ending in `/`; empty when the project is the root.
    pub prefix: String,
    /// Why the paths do not start where a reader would expect, when they
    /// do not: a notification of the log.
    pub note: Option<String>,
}

impl Root {
    /// `root` and `project` must be absolute, `project` inside `root`.
    pub fn new(root: &Path, project: &Path, note: Option<String>) -> Root {
        let rel = project.strip_prefix(root).unwrap_or(Path::new(""));
        let mut prefix = String::new();
        for part in rel.components() {
            prefix.push_str(&encode(&part.as_os_str().to_string_lossy()));
            prefix.push('/');
        }
        let mut uri = String::from("file://");
        let abs = root.to_string_lossy().replace('\\', "/");
        if !abs.starts_with('/') {
            uri.push('/');
        }
        uri.push_str(&encode(&abs));
        if !uri.ends_with('/') {
            uri.push('/');
        }
        Root { uri, prefix, note }
    }
}

/// Percent-encodes what a URI path cannot hold as is.
fn encode(path: &str) -> String {
    let mut out = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The rule id of a user promise; a prefix keeps it apart from the built-in
/// ones whatever the user names it.
pub fn user_rule(name: &str) -> String {
    format!("promise/{name}")
}

/// The rule id of a hand-written TLA+ refinement check (#25).
pub fn refinement_rule(name: &str) -> String {
    format!("refinement/{name}")
}

fn description(p: Promise) -> &'static str {
    match p {
        Promise::TerminalIsFinal => "No transition leaves a terminal status.",
        Promise::TransitionIsGuarded => {
            "Each status write, on its own, enforces where it starts from: its where constrains the status, or a lock taken before the tested read guards it."
        }
        Promise::NoStaleTransition => {
            "When a transition lands, the status still satisfies every condition on it the code tested on the way there."
        }
        Promise::NoDeadState => {
            "Every status is reachable, and every non-terminal status has a transition out."
        }
        Promise::FollowsTransitionTable => {
            "Every transition the code can make is in its declared *_PREDECESSORS table."
        }
    }
}

/// The log, with paths under `root`.
pub fn render(report: &Report, root: &Root) -> Value {
    let mut rules = Vec::new();
    for p in Promise::ALL {
        rules.push(json!({
            "id": p.name(),
            "name": p.name(),
            "shortDescription": { "text": description(p) },
            "helpUri": HELP,
            "defaultConfiguration": { "level": "error" },
        }));
    }
    for p in &report.promises {
        rules.push(json!({
            "id": user_rule(&p.promise),
            "name": p.promise,
            "shortDescription": { "text": format!("The promise {} on {}, written at {}.", p.promise, p.entity, p.at) },
            "defaultConfiguration": { "level": "error" },
        }));
    }
    for r in &report.refinements {
        rules.push(json!({
            "id": refinement_rule(&r.name),
            "name": r.name,
            "shortDescription": { "text": format!("Refinement {} of {} against {} (module {}).", r.name, r.entity, r.spec, r.module) },
            "defaultConfiguration": { "level": "error" },
        }));
    }
    rules.push(json!({
        "id": CAVEAT,
        "name": CAVEAT,
        "shortDescription": { "text": "A limit on what a verdict covers, such as a row that may start in any state or a value that left the checked range." },
        "defaultConfiguration": { "level": "note" },
    }));
    rules.push(json!({
        "id": ASSUMPTION,
        "name": ASSUMPTION,
        "shortDescription": { "text": "A declared [trust] assumption that verdicts hold conditional on." },
        "defaultConfiguration": { "level": "note" },
    }));
    rules.push(json!({
        "id": NOT_COVERED,
        "name": NOT_COVERED,
        "shortDescription": { "text": "Code anabasis does not understand: modeled as \"anything may happen\", or left out of the model." },
        "defaultConfiguration": { "level": "warning" },
    }));
    let index = |id: &str| {
        rules
            .iter()
            .position(|r| r["id"] == id)
            .expect("every rule a result names is listed")
    };

    let mut results = Vec::new();
    for p in &report.promises {
        let rule = user_rule(&p.promise);
        for f in p.per_place() {
            let trace = f.trace();
            let mut text = format!(
                "{} on {} is violated: this step can leave the row breaking the promise ({}).",
                p.promise, p.entity, p.at
            );
            push_notes(&mut text, &caveats(&p.notes, p.scope.as_ref()));
            text.push_str("\n\nHow it happens:");
            push_trace(&mut text, &trace);
            results.push(json!({
                "ruleId": rule,
                "ruleIndex": index(&rule),
                "level": "error",
                "message": { "text": text },
                "locations": [location(root, f.at, None)],
                "relatedLocations": [{
                    "id": 1,
                    "physicalLocation": physical(root, &p.at),
                    "message": { "text": format!("the promise {}", p.promise) },
                }],
                "codeFlows": [code_flow(root, "how it happens", &trace, &p.at)],
                "properties": { "entity": p.entity, "promise": p.promise },
            }));
            let name = [
                rule.as_str(),
                p.entity.as_str(),
                f.at.file.as_str(),
                function(f.function),
            ];
            mark(
                results.last_mut().expect("just pushed"),
                &name,
                Some(f.at),
                report,
                &[f.baseline],
            );
        }
    }
    for r in &report.refinements {
        let rule = refinement_rule(&r.name);
        let spec_loc = Loc {
            file: r.spec.clone(),
            line: 1,
            column: 1,
        };
        for f in &r.findings {
            let mut text = format!(
                "refinement {} on {} against {} is violated ({} {} failed).",
                r.name, r.entity, r.spec, f.kind, f.property
            );
            push_notes(&mut text, &caveats(&r.notes, r.scope.as_ref()));
            text.push_str("\n\nHow it happens:");
            push_trace(&mut text, &f.trace);
            results.push(json!({
                "ruleId": rule,
                "ruleIndex": index(&rule),
                "level": "error",
                "message": { "text": text },
                "locations": [location(root, &f.at, None)],
                "relatedLocations": [{
                    "id": 1,
                    "physicalLocation": physical(root, &spec_loc),
                    "message": { "text": format!("the TLA+ specification {} ({})", r.spec, r.module) },
                }],
                "codeFlows": [code_flow(root, "how it happens", &f.trace, &spec_loc)],
                "properties": {
                    "entity": r.entity,
                    "refinement": r.name,
                    "spec": r.spec,
                    "kind": f.kind,
                    "property": f.property,
                },
            }));
            let name = [
                rule.as_str(),
                r.entity.as_str(),
                f.at.file.as_str(),
                function(f.function.as_deref()),
            ];
            mark(
                results.last_mut().expect("just pushed"),
                &name,
                Some(&f.at),
                report,
                &[None],
            );
        }
    }
    for e in &report.entities {
        for p in &e.promises {
            let rule = p.promise.name();
            for f in p.per_place() {
                let mut text = format!("{rule} is violated on {}: ", e.entity);
                let (at, flows, extra) = match &f {
                    PlaceFinding::Write {
                        at, transitions, ..
                    } => {
                        let list: Vec<String> = transitions
                            .iter()
                            .map(|t| format!("{} -> {}", t.from, t.to))
                            .collect();
                        let _ = write!(text, "this write can make {}.", list.join(", "));
                        push_notes(&mut text, &caveats(&e.notes, e.scope.as_ref()));
                        let mut flows = Vec::with_capacity(transitions.len());
                        for t in transitions {
                            let trace = t.trace();
                            let _ = write!(text, "\n\nHow {} -> {} happens:", t.from, t.to);
                            push_trace(&mut text, &trace);
                            flows.push(code_flow(
                                root,
                                &format!("{} -> {}", t.from, t.to),
                                &trace,
                                e.at.as_ref().unwrap_or(at),
                            ));
                        }
                        let extra = json!({ "transitions": list });
                        (*at, flows, extra)
                    }
                    PlaceFinding::Unguarded { at, .. } => {
                        text.push_str("this write constrains no status, and no lock taken before a tested read guards it.");
                        push_notes(&mut text, &caveats(&e.notes, e.scope.as_ref()));
                        (*at, vec![], json!({}))
                    }
                    PlaceFinding::State {
                        state,
                        at,
                        unreachable,
                        ..
                    } => {
                        let why = if *unreachable {
                            "no run reaches it"
                        } else {
                            "no transition leaves it"
                        };
                        let _ = write!(text, "the status {state}: {why}.");
                        push_notes(&mut text, &caveats(&e.notes, e.scope.as_ref()));
                        (
                            *at,
                            vec![],
                            json!({ "state": state, "unreachable": unreachable }),
                        )
                    }
                };
                let mut result = json!({
                    "ruleId": rule,
                    "ruleIndex": index(rule),
                    "level": "error",
                    "message": { "text": text },
                    "locations": [location(root, at, None)],
                    "properties": { "entity": e.entity, "finding": extra },
                });
                if !flows.is_empty() {
                    result["codeFlows"] = Value::Array(flows);
                }
                let (name, marks): (Vec<&str>, Vec<Option<Mark>>) = match &f {
                    PlaceFinding::Write {
                        at,
                        function: fun,
                        transitions,
                    } => (
                        vec![rule, e.entity.as_str(), at.file.as_str(), function(*fun)],
                        transitions.iter().map(|t| t.baseline).collect(),
                    ),
                    PlaceFinding::Unguarded {
                        at,
                        function: fun,
                        baseline,
                    } => (
                        vec![rule, e.entity.as_str(), at.file.as_str(), function(*fun)],
                        vec![*baseline],
                    ),
                    PlaceFinding::State {
                        state,
                        unreachable,
                        baseline,
                        ..
                    } => (
                        vec![
                            rule,
                            e.entity.as_str(),
                            state,
                            if *unreachable {
                                "unreachable"
                            } else {
                                "dead-end"
                            },
                        ],
                        vec![*baseline],
                    ),
                };
                let place = match &f {
                    PlaceFinding::Write { at, .. } | PlaceFinding::Unguarded { at, .. } => {
                        Some(*at)
                    }
                    PlaceFinding::State { .. } => None,
                };
                mark(&mut result, &name, place, report, &marks);
                results.push(result);
            }
        }
    }
    // Two violations of one name (two writes in one function) get the
    // fingerprint of their name and their rank in source order, so code
    // scanning never folds a new alert into a known one.
    // The order is by line and column as numbers, as the baseline's: the
    // report orders writes by their `file:line:column` text, where 100
    // comes before 99.
    let mut order: Vec<(String, String, u64, u64, usize)> = results
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let name = r["partialFingerprints"][FINGERPRINT].as_str()?.to_owned();
            let place = &r["locations"][0]["physicalLocation"];
            Some((
                name,
                place["artifactLocation"]["uri"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
                place["region"]["startLine"].as_u64().unwrap_or(0),
                place["region"]["startColumn"].as_u64().unwrap_or(0),
                i,
            ))
        })
        .collect();
    order.sort();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (name, .., i) in order {
        let n = seen.entry(name.clone()).or_default();
        *n += 1;
        results[i]["partialFingerprints"][FINGERPRINT] = json!(format!("{name}:{n}"));
    }
    for a in &report.assumptions {
        results.push(json!({
            "ruleId": ASSUMPTION,
            "ruleIndex": index(ASSUMPTION),
            "level": "note",
            "message": { "text": format!("Assumed under {}: {}", a.origin, a.why) },
            "locations": [location(root, &a.at, None)],
            "properties": { "origin": a.origin, "package": a.package },
        }));
    }
    for u in &report.uncovered {
        results.push(json!({
            "ruleId": NOT_COVERED,
            "ruleIndex": index(NOT_COVERED),
            "level": "warning",
            "message": { "text": format!("Not covered (modeled as \"anything may happen\", or left out): {}", u.why) },
            "locations": [location(root, &u.at, None)],
        }));
    }

    // One caveat per promise or entity, its notes together: code scanning
    // folds results with the same rule on the same line into one alert.
    for p in &report.promises {
        let notes = caveats(&p.notes, p.scope.as_ref());
        if !notes.is_empty() {
            results.push(json!({
                "ruleId": CAVEAT,
                "ruleIndex": index(CAVEAT),
                "level": "note",
                "message": { "text": format!("{} on {} ({}):\n{}", p.promise, p.entity, p.verdict, notes.join("\n")) },
                "locations": [location(root, &p.at, None)],
                "properties": { "entity": p.entity, "promise": p.promise },
            }));
        }
    }
    for r in &report.refinements {
        let notes = caveats(&r.notes, r.scope.as_ref());
        if !notes.is_empty() {
            let spec_loc = Loc {
                file: r.spec.clone(),
                line: 1,
                column: 1,
            };
            results.push(json!({
                "ruleId": CAVEAT,
                "ruleIndex": index(CAVEAT),
                "level": "note",
                "message": { "text": format!("refinement {} on {} ({}):\n{}", r.name, r.entity, r.verdict, notes.join("\n")) },
                "locations": [location(root, &spec_loc, None)],
                "properties": { "entity": r.entity, "refinement": r.name },
            }));
        }
    }
    for e in &report.entities {
        let notes = caveats(&e.notes, e.scope.as_ref());
        if let (Some(at), false) = (&e.at, notes.is_empty()) {
            results.push(json!({
                "ruleId": CAVEAT,
                "ruleIndex": index(CAVEAT),
                "level": "note",
                "message": { "text": format!("{}:\n{}", e.entity, notes.join("\n")) },
                "locations": [location(root, at, None)],
                "properties": { "entity": e.entity },
            }));
        }
    }

    let mut notes: Vec<String> = report.notes.clone();
    notes.extend(root.note.clone());
    for p in &report.promises {
        notes.extend(
            p.notes
                .iter()
                .map(|n| format!("{} on {}: {n}", p.promise, p.entity)),
        );
    }
    for r in &report.refinements {
        notes.extend(
            r.notes
                .iter()
                .map(|n| format!("refinement {} on {}: {n}", r.name, r.entity)),
        );
    }
    for e in &report.entities {
        notes.extend(e.notes.iter().map(|n| format!("{}: {n}", e.entity)));
    }
    if let Some(b) = &report.baseline {
        for e in &b.stale {
            notes.push(format!("{}: no longer found: {e}", b.file));
        }
    }
    if !report.unchanged.is_empty() {
        let since = report
            .since
            .as_deref()
            .map(|s| format!(" since {s}"))
            .unwrap_or_default();
        notes.push(format!(
            "Unchanged{since}, not checked: {}",
            report.unchanged.join(", ")
        ));
    }
    if !report.assumptions.is_empty() {
        let noun = if report.assumptions.len() == 1 {
            "declared assumption"
        } else {
            "declared assumptions"
        };
        notes.push(format!(
            "Verdicts hold under {} {noun} from [trust].",
            report.assumptions.len()
        ));
    }
    let notifications: Vec<Value> = notes
        .iter()
        .map(|n| json!({ "level": "note", "message": { "text": n } }))
        .collect();

    json!({
        "$schema": SCHEMA,
        "version": "2.1.0",
        "runs": [{
            "tool": { "driver": {
                "name": "anabasis",
                "version": env!("CARGO_PKG_VERSION"),
                "informationUri": "https://github.com/IsraelAraujo70/anabasis",
                "rules": rules,
            }},
            "invocations": [{
                "executionSuccessful": true,
                "toolExecutionNotifications": notifications,
            }],
            "originalUriBaseIds": { "SRCROOT": { "uri": root.uri } },
            "columnKind": "unicodeCodePoints",
            "results": results,
            "properties": { "report": report },
        }],
    })
}

fn function(f: Option<&str>) -> &str {
    f.unwrap_or(TOP_LEVEL)
}

/// Gives a violation result its fingerprint (the finding's name, without
/// the transition) and, with a baseline, its `baselineState`: `unchanged`
/// when every finding it holds is known, else `new`; a known result is
/// suppressed, as accepted outside the code.
fn mark(
    result: &mut Value,
    name: &[&str],
    at: Option<&Loc>,
    report: &Report,
    marks: &[Option<Mark>],
) {
    let mut name = name.join(" ");
    // As in the baseline: a finding at code the extractor cannot follow.
    if at.is_some_and(|at| report.uncovered.iter().any(|u| !u.exact && &u.at == at)) {
        name.push_str(" opaque");
    }
    result["partialFingerprints"] = json!({ FINGERPRINT: name });
    let Some(b) = &report.baseline else {
        return;
    };
    let known = marks.iter().all(|m| *m == Some(Mark::Known));
    result["baselineState"] = json!(if known { "unchanged" } else { "new" });
    if known {
        result["suppressions"] = json!([{
            "kind": "external",
            "justification": format!("accepted in {}", b.file),
        }]);
    }
}

/// The notes of a model, then what a declared scope says about its verdicts.
fn caveats(notes: &[String], scope: Option<&ScopeReport>) -> Vec<String> {
    let mut out = notes.to_vec();
    out.extend(scope.map(super::report::scope_text).unwrap_or_default());
    out
}

fn push_notes(text: &mut String, notes: &[String]) {
    for n in notes {
        let _ = write!(text, "\nNote: {n}");
    }
}

fn who(s: &Step) -> String {
    if s.run == 0 {
        s.process.clone()
    } else {
        format!("{} #{}", s.process, s.run)
    }
}

fn push_trace(text: &mut String, trace: &[Step]) {
    for (i, s) in trace.iter().enumerate() {
        let _ = write!(text, "\n{:>3}. {}: {}", i + 1, who(s), s.what);
        if s.run != 0 {
            let _ = write!(text, "\n     at {}", s.at);
        }
    }
}

/// A step with no place in the code, such as the row existing at the start.
fn placeless(at: &Loc) -> bool {
    at.line == 0
}

fn physical(root: &Root, at: &Loc) -> Value {
    json!({
        "artifactLocation": { "uri": format!("{}{}", root.prefix, encode(&at.file)), "uriBaseId": ROOT },
        "region": { "startLine": at.line, "startColumn": at.column.max(1) },
    })
}

fn location(root: &Root, at: &Loc, message: Option<String>) -> Value {
    let mut loc = if placeless(at) {
        json!({})
    } else {
        json!({ "physicalLocation": physical(root, at) })
    };
    if let Some(m) = message {
        loc["message"] = json!({ "text": m });
    }
    loc
}

/// A counterexample as one thread flow: SARIF threads would split the
/// interleaving, which is the point of the trace, so each step names its run.
/// A step with no place in the code (the row existing at the start) is put
/// at `anchor`, the entity's status field or the promise: code scanning
/// rejects a thread flow step without a physical location.
fn code_flow(root: &Root, title: &str, trace: &[Step], anchor: &Loc) -> Value {
    let locations: Vec<Value> = trace
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mut step = json!({
                "location": location(
                    root,
                    if placeless(&s.at) { anchor } else { &s.at },
                    Some(format!("{}. {}: {}", i + 1, who(s), s.what)),
                ),
                "executionOrder": i + 1,
            });
            if !s.via.is_empty() {
                let frames: Vec<Value> = s
                    .via
                    .iter()
                    .rev()
                    .map(|v| json!({ "location": location(root, v, None) }))
                    .collect();
                step["stack"] = json!({ "frames": frames });
            }
            step
        })
        .collect();
    json!({
        "message": { "text": title },
        "threadFlows": [{ "locations": locations }],
    })
}
