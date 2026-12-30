//! `anabasis compare`: what two targets answered to the same specs, and what each left in its
//! database. It reads the evidence of two runs that were already made, one for each target, and
//! says where they are not equal, also where no `expect` looks.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Number, Value, json};

use crate::exit::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::markdown::md_prose;
use crate::redact::{self, REDACTED, REDACTED_JWT};
use crate::replay::ReplayIndex;
use crate::suite::SuiteOutput;

/// Differences of one spec that are listed; the others are only counted.
const MAX_LISTED: usize = 20;

/// Characters of a line of the report.
const MAX_LINE: usize = redact::MAX_ONE_LINE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Same,
    Different,
    /// Nothing different was seen, and not all of it could be compared.
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Difference {
    pub step: String,
    /// `status`, or where it is in the `body` or in the `rows`.
    pub path: String,
    /// `None` when there is nothing there.
    pub a: Option<Value>,
    pub b: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpecComparison {
    pub id: String,
    pub verdict: Verdict,
    /// Steps whose answers or rows were held to each other.
    pub compared: usize,
    pub differences: Vec<Difference>,
    /// How many more there are.
    #[serde(skip_serializing_if = "is_zero")]
    pub more_differences: usize,
    /// Why it is not `same`, when no difference tells.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_compared: Vec<String>,
    /// Secrets, which the evidence does not keep.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub hidden: BTreeSet<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub verdict: Verdict,
    pub a: PathBuf,
    pub b: PathBuf,
    /// What `--ignore` left out, and how many times.
    pub ignored: BTreeMap<String, usize>,
    pub specs: Vec<SpecComparison>,
}

/// One spec in the evidence of a run.
struct Run {
    passed: bool,
    steps: Vec<Line>,
}

/// What a step received.
struct Line {
    name: String,
    kind: String,
    received: Value,
}

/// Compares the evidence in `a` with that in `b`: each the `--out` of `run <SPEC>` or of
/// `run <DIR>`.
pub fn compare(a: &Path, b: &Path, ignore: &[String]) -> Result<Comparison> {
    if ignore.iter().any(|f| f.split('.').any(str::is_empty)) {
        bail!(
            "--ignore takes the name of a field, or the end of its path: `created_at`, `meta.id`"
        );
    }
    let (runs_a, runs_b) = (load(a)?, load(b)?);
    if !runs_a.keys().any(|id| runs_b.contains_key(id)) {
        bail!(
            "'{}' and '{}' have no spec in common: run the same specs on both targets",
            a.display(),
            b.display()
        );
    }
    let mut ignored: BTreeMap<String, usize> = ignore.iter().map(|f| (f.clone(), 0)).collect();
    let ids: BTreeSet<&String> = runs_a.keys().chain(runs_b.keys()).collect();
    let mut specs = Vec::new();
    for id in ids {
        specs.push(match (runs_a.get(id), runs_b.get(id)) {
            (Some(a), Some(b)) => {
                compare_spec(id, a, b, &mut ignored).with_context(|| format!("spec '{id}'"))?
            }
            (in_a, _) => {
                let only = if in_a.is_some() { a } else { b };
                let mut spec = SpecComparison::new(id);
                let why = format!("it is only in '{}'", only.display());
                spec.not_compared.push(why);
                spec.judged()
            }
        });
    }
    let has = |v: Verdict| specs.iter().any(|s| s.verdict == v);
    let verdict = match () {
        () if has(Verdict::Different) => Verdict::Different,
        () if has(Verdict::Inconclusive) => Verdict::Inconclusive,
        () => Verdict::Same,
    };
    Ok(Comparison {
        verdict,
        a: a.to_path_buf(),
        b: b.to_path_buf(),
        ignored,
        specs,
    })
}

fn load(dir: &Path) -> Result<BTreeMap<String, Run>> {
    let parse = |file: &Path| -> Result<String> {
        std::fs::read_to_string(file)
            .with_context(|| format!("failed to read '{}'", file.display()))
    };
    let suite = dir.join("suite.json");
    if suite.is_file() {
        let suite: SuiteOutput = serde_json::from_str(&parse(&suite)?)
            .with_context(|| format!("'{}' is not a suite.json", suite.display()))?;
        let items = suite.items.into_iter().map(|item| {
            let steps = match &item.evidence {
                Some(file) if file.is_file() => lines(&parse(file)?)?,
                _ => Vec::new(),
            };
            let passed = item.status == crate::suite::SuiteStatus::Pass;
            Ok((item.id, Run { passed, steps }))
        });
        return items.collect();
    }
    let index = dir.join("replay.json");
    if !index.is_file() {
        bail!(
            "'{}' has no suite.json and no replay.json: give the --out of `anabasis run`",
            dir.display()
        );
    }
    let index: ReplayIndex = serde_json::from_str(&parse(&index)?)
        .with_context(|| format!("'{}' is not a replay.json", index.display()))?;
    let [run] = &index.executions[..] else {
        bail!(
            "'{}' has {} runs, and one was expected: give the --out of `anabasis run`",
            dir.display(),
            index.executions.len()
        );
    };
    let steps = match &run.steps {
        Some(file) => lines(&parse(&dir.join(file))?)?,
        None => Vec::new(),
    };
    let passed = run.outcome == "Pass";
    Ok(BTreeMap::from([(index.id, Run { passed, steps })]))
}

/// The steps of the spec. What comes before the first one is the same setup for both.
fn lines(text: &str) -> Result<Vec<Line>> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let mut line: Value = serde_json::from_str(line).context("a line of evidence is cut")?;
        let text = |key: &str| line[key].as_str().unwrap_or_default().to_string();
        let (name, kind) = (text("name"), text("type"));
        if line["step"].as_u64().unwrap_or(0) > 0 && kind != "formal_observe" {
            out.push(Line {
                name,
                kind,
                received: line["received"].take(),
            });
        }
    }
    Ok(out)
}

impl SpecComparison {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            verdict: Verdict::Same,
            compared: 0,
            differences: Vec::new(),
            more_differences: 0,
            not_compared: Vec::new(),
            hidden: BTreeSet::new(),
        }
    }

    fn judged(mut self) -> Self {
        if self.compared == 0 && self.not_compared.is_empty() {
            self.not_compared
                .push("no step of it asks a service or reads the database".into());
        }
        self.verdict = match () {
            () if !self.differences.is_empty() => Verdict::Different,
            () if !self.not_compared.is_empty() => Verdict::Inconclusive,
            () => Verdict::Same,
        };
        self
    }
}

fn compare_spec(
    id: &str,
    a: &Run,
    b: &Run,
    ignored: &mut BTreeMap<String, usize>,
) -> Result<SpecComparison> {
    let mut walk = Walk {
        spec: SpecComparison::new(id),
        step: String::new(),
        ignored,
    };
    // A run that passed made every step that its spec has.
    let (in_a, in_b) = (a.steps.len(), b.steps.len());
    if (a.passed && in_b > in_a) || (b.passed && in_a > in_b) {
        bail!(
            "the runs are of different versions of it: {in_a} steps in one and {in_b} in the other"
        );
    }
    for (a, b) in a.steps.iter().zip(&b.steps) {
        if (&a.name, &a.kind) != (&b.name, &b.kind) {
            bail!(
                "the runs are of different versions of it: a step is '{}' in one and '{}' in the other",
                a.name,
                b.name
            );
        }
        walk.step.clone_from(&a.name);
        let is_race = a.kind == "http_concurrent";
        let (Some(mut a), Some(mut b)) = (comparable(a), comparable(b)) else {
            continue;
        };
        if is_race {
            // Who arrives first is luck, and what is left out says nothing of who is who.
            for all in [&mut a, &mut b].into_iter().filter_map(Value::as_array_mut) {
                all.sort_by_cached_key(|one| {
                    walk.without_ignored(&mut Vec::new(), one).to_string()
                });
            }
        }
        walk.spec.compared += 1;
        walk.values(&mut Vec::new(), Some(&a), Some(&b));
    }
    let mut spec = walk.spec;
    // A run ends at the first step that does not do what the spec says.
    let last = a.steps.len().min(b.steps.len());
    let ended = match (a.passed, b.passed) {
        (true, true) => None,
        (false, false) => Some("neither run passed"),
        (true, false) => Some("the run in B did not pass"),
        (false, true) => Some("the run in A did not pass"),
    };
    if let Some(ended) = ended {
        let at = a.steps.get(last.wrapping_sub(1));
        spec.not_compared.push(match at {
            Some(line) => format!("{ended}, so nothing after '{}' was compared", line.name),
            None => format!("{ended}, and no step was made"),
        });
    }
    Ok(spec.judged())
}

/// What the service answered, or the rows of the database. The other kinds of step say of the
/// target itself what no two have equal: its log, its queues, how long it took.
fn comparable(line: &Line) -> Option<Value> {
    let answer = |r: &Value| json!({ "status": r["status"], "headers": r["headers"], "body": r["body"], "error": r["error"] });
    let received = &line.received;
    match line.kind.as_str() {
        "http" => Some(answer(received)),
        "http_concurrent" => Some(received.as_array()?.iter().map(answer).collect()),
        "sql" | "sql_write" => Some(json!({ "rows": received["rows"] })),
        "wait_until" if received.get("rows").is_some() => Some(json!({ "rows": received["rows"] })),
        "wait_until" if received.get("status").is_some() => Some(answer(received)),
        _ => None,
    }
}

struct Walk<'a> {
    spec: SpecComparison,
    step: String,
    ignored: &'a mut BTreeMap<String, usize>,
}

impl Walk<'_> {
    fn values(&mut self, path: &mut Vec<String>, a: Option<&Value>, b: Option<&Value>) {
        if let Some(rule) = self.rule_for(path) {
            *self.ignored.entry(rule).or_default() += 1;
            return;
        }
        match (a, b) {
            (Some(Value::Object(a)), Some(Value::Object(b))) => {
                self.cut_text(path, a, b);
                let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
                for key in keys {
                    path.push(key.clone());
                    self.values(path, a.get(key), b.get(key));
                    path.pop();
                }
            }
            (Some(Value::Array(a)), Some(Value::Array(b))) => {
                if a.len() != b.len() {
                    path.push("length".into());
                    self.differ(path, Some(&json!(a.len())), Some(&json!(b.len())));
                    path.pop();
                }
                for (i, (a, b)) in a.iter().zip(b).enumerate() {
                    path.push(i.to_string());
                    self.values(path, Some(a), Some(b));
                    path.pop();
                }
            }
            (Some(Value::String(a)), Some(Value::String(b)))
                if a == b && [REDACTED, REDACTED_JWT].iter().any(|r| a.contains(r)) =>
            {
                let at = format!("'{}': {}", self.step, path.join("."));
                self.spec.hidden.insert(at);
            }
            (Some(a), Some(b)) if equal(a, b) => {}
            (a, b) => self.differ(path, a, b),
        }
    }

    /// What is held to the other side, with each number written in one way.
    fn without_ignored(&self, path: &mut Vec<String>, value: &Value) -> Value {
        match value {
            Value::Object(all) => {
                let mut out = Map::new();
                for (key, value) in all {
                    path.push(key.clone());
                    if self.rule_for(path).is_none() {
                        out.insert(key.clone(), self.without_ignored(path, value));
                    }
                    path.pop();
                }
                Value::Object(out)
            }
            Value::Array(all) => (all.iter())
                .map(|value| self.without_ignored(path, value))
                .collect(),
            Value::Number(n) => whole(n).map_or_else(|| value.clone(), |n| n.to_string().into()),
            _ => value.clone(),
        }
    }

    /// The evidence keeps only the beginning of an answer that is not JSON.
    fn cut_text(&mut self, path: &[String], a: &Map<String, Value>, b: &Map<String, Value>) {
        let is_cut = |body: &Map<String, Value>| {
            let preview = body.get("preview").and_then(Value::as_str);
            body.contains_key("bytes")
                && preview.is_some_and(|p| p.ends_with('…') || p.starts_with("hex:"))
        };
        if path.last().is_some_and(|p| p == "body") && (is_cut(a) || is_cut(b)) {
            self.spec.not_compared.push(format!(
                "'{}' did not answer JSON, and only the size and the beginning of the answer were compared",
                self.step
            ));
        }
    }

    /// The `--ignore` that a path ends with, without counting the places in lists.
    fn rule_for(&self, path: &[String]) -> Option<String> {
        let names: Vec<&str> = (path.iter().map(String::as_str))
            .filter(|p| !p.bytes().all(|b| b.is_ascii_digit()))
            .collect();
        // The first one is `status`, `body` or `rows`, and is not a field.
        let fields = names.get(1..).filter(|_| {
            !path
                .last()
                .is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit()))
        })?;
        let mut rules = self.ignored.keys();
        rules
            .find(|rule| {
                let rule: Vec<&str> = rule.split('.').collect();
                fields.ends_with(&rule)
            })
            .cloned()
    }

    fn differ(&mut self, path: &[String], a: Option<&Value>, b: Option<&Value>) {
        if self.spec.differences.len() == MAX_LISTED {
            self.spec.more_differences += 1;
            return;
        }
        self.spec.differences.push(Difference {
            step: self.step.clone(),
            path: path.join("."),
            a: a.cloned(),
            b: b.cloned(),
        });
    }
}

/// 10 and 10.0 are the same number in JSON, and "10" is not one.
fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) if x.is_f64() != y.is_f64() => {
            whole(x).is_some() && whole(x) == whole(y)
        }
        _ => a == b,
    }
}

/// The value of a whole number, to its last digit.
fn whole(n: &Number) -> Option<i128> {
    let float = || n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 1e30);
    (n.as_i64().map(i128::from))
        .or_else(|| n.as_u64().map(i128::from))
        .or_else(|| float().map(|f| f as i128))
}

impl Comparison {
    pub fn exit_code(&self) -> u8 {
        match self.verdict {
            Verdict::Same => EXIT_OK,
            Verdict::Different => EXIT_FAIL,
            Verdict::Inconclusive => EXIT_INCONCLUSIVE,
        }
    }

    pub fn json(&self) -> Result<String> {
        let all = serde_json::to_value(self).context("failed to serialize the comparison")?;
        Ok(serde_json::to_string_pretty(&redact::value(&all, &[]))?)
    }

    pub fn render_markdown(&self) -> String {
        let count = |v: Verdict| self.specs.iter().filter(|s| s.verdict == v).count();
        let mut out = format!(
            "# Comparison: {} same, {} different, {} inconclusive\n\n- A: `{}`\n- B: `{}`\n",
            count(Verdict::Same),
            count(Verdict::Different),
            count(Verdict::Inconclusive),
            self.a.display(),
            self.b.display()
        );
        for (rule, times) in &self.ignored {
            let _ = match times {
                0 => writeln!(
                    out,
                    "- `--ignore {rule}` left nothing out: is it the right name?"
                ),
                n => writeln!(out, "- `--ignore {rule}` left {n} values out"),
            };
        }
        let shown = |v: &Option<Value>| match v {
            None => "nothing".to_string(),
            Some(v) => redact::one_line(&v.to_string())
                .replace('|', "\\|")
                .replace('`', "'"),
        };
        for spec in &self.specs {
            let verdict = match spec.verdict {
                Verdict::Same => "same",
                Verdict::Different => "DIFFERENT",
                Verdict::Inconclusive => "inconclusive",
            };
            let _ = writeln!(
                out,
                "\n## {}: {verdict} ({} steps compared)\n",
                md_prose(&spec.id, MAX_LINE),
                spec.compared
            );
            if !spec.differences.is_empty() {
                out.push_str("| Step | Where | A | B |\n|---|---|---|---|\n");
            }
            for d in &spec.differences {
                let step = md_prose(&d.step, MAX_LINE);
                let _ = writeln!(
                    out,
                    "| {step} | `{}` | `{}` | `{}` |",
                    redact::one_line(&d.path).replace('|', "\\|"),
                    shown(&d.a),
                    shown(&d.b)
                );
            }
            if spec.more_differences > 0 {
                let _ = writeln!(out, "\n{} more differences.", spec.more_differences);
            }
            for why in &spec.not_compared {
                let _ = writeln!(out, "- {}", md_prose(why, MAX_LINE));
            }
            for at in &spec.hidden {
                let _ = writeln!(out, "- a secret, not compared: {}", md_prose(at, MAX_LINE));
            }
        }
        out
    }

    /// Writes `compare.json` and `compare.md`.
    pub fn write(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create '{}'", dir.display()))?;
        std::fs::write(dir.join("compare.json"), self.json()? + "\n")?;
        std::fs::write(dir.join("compare.md"), self.render_markdown())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `--out` of a run of the spec `s`, with these steps: name, type and what came.
    fn run(outcome: &str, steps: &[(&str, &str, Value)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut text =
            json!({ "step": 0, "type": "context", "name": "c", "received": 1 }).to_string();
        for (i, (name, kind, received)) in steps.iter().enumerate() {
            let line = json!({ "step": i + 1, "type": kind, "name": name, "received": received });
            text += &format!("\n{line}");
        }
        std::fs::write(dir.path().join("steps.jsonl"), text).unwrap();
        let index = json!({
            "format": 1, "command": "run", "id": "s", "title": "s", "source": "s", "verdict": outcome,
            "executions": [{
                "label": "run", "side": "run", "outcome": outcome, "summary": "", "duration_ms": 1,
                "steps": "steps.jsonl",
            }],
        });
        std::fs::write(dir.path().join("replay.json"), index.to_string()).unwrap();
        dir
    }

    fn passed(steps: &[(&str, &str, Value)]) -> tempfile::TempDir {
        run("Pass", steps)
    }

    fn of(a: &tempfile::TempDir, b: &tempfile::TempDir, ignore: &[&str]) -> Comparison {
        let ignore: Vec<String> = ignore.iter().map(|s| s.to_string()).collect();
        compare(a.path(), b.path(), &ignore).unwrap()
    }

    fn body(body: Value) -> [(&'static str, &'static str, Value); 1] {
        [("get", "http", json!({ "status": 200, "body": body }))]
    }

    #[test]
    fn says_where_two_targets_are_not_equal() {
        let a = passed(&[
            (
                "get",
                "http",
                json!({ "status": 200, "body": { "total": "10.00", "n": 1.0, "at": 5 } }),
            ),
            (
                "rows",
                "sql",
                json!({ "rows": [{ "id": 1, "at": 1 }, { "id": 2, "at": 2 }] }),
            ),
            ("log", "log", json!({ "lines": 1 })),
        ]);
        let b = passed(&[
            (
                "get",
                "http",
                json!({ "status": 201, "body": { "total": 10.0, "n": 1, "new": null } }),
            ),
            ("rows", "sql", json!({ "rows": [{ "id": 1, "at": 9 }] })),
            ("log", "log", json!({ "lines": 2 })),
        ]);
        let all = of(&a, &b, &["at"]);
        assert_eq!((all.verdict, all.exit_code()), (Verdict::Different, 1));
        assert_eq!(all.ignored["at"], 2);
        let spec = &all.specs[0];
        assert_eq!(spec.compared, 2);
        let where_: Vec<_> = spec.differences.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(where_, ["body.new", "body.total", "status", "rows.length"]);
        assert_eq!(
            (&spec.differences[0].a, &spec.differences[0].b),
            (&None, &Some(Value::Null))
        );
        let shown = all.render_markdown();
        assert!(
            shown.contains("| get | `body.total` | `\"10.00\"` | `10.0` |"),
            "{shown}"
        );
    }

    #[test]
    fn the_same_answers_are_the_same_in_any_order_of_arrival() {
        let shot = |status: u16, ms: u16| json!({ "status": status, "body": {}, "sent_ms": ms });
        let a = passed(&[(
            "race",
            "http_concurrent",
            json!([shot(201, 1), shot(409, 2)]),
        )]);
        let b = passed(&[(
            "race",
            "http_concurrent",
            json!([shot(409, 7), shot(201, 9)]),
        )]);
        let all = of(&a, &b, &[]);
        assert_eq!((all.verdict, all.exit_code()), (Verdict::Same, 0));

        // What is ignored does not say which one is which.
        let shot = |at: u8, id: Value| json!({ "status": 201, "body": { "at": at, "id": id } });
        let of_ids = |shots: Value| passed(&[("race", "http_concurrent", shots)]);
        let a = of_ids(json!([shot(1, json!(2)), shot(2, json!(1))]));
        let b = of_ids(json!([shot(1, json!(1)), shot(2, json!(2.0))]));
        let all = of(&a, &b, &["at"]);
        assert_eq!((all.verdict, all.ignored["at"]), (Verdict::Same, 2));
        assert_eq!(of(&a, &b, &[]).verdict, Verdict::Different);
    }

    #[test]
    fn a_number_is_compared_to_its_last_digit() {
        let of = |a: Value, b: Value| equal(&a, &b);
        assert!(of(json!(10), json!(10.0)));
        assert!(!of(json!(10), json!("10")));
        assert!(!of(
            json!(9_007_199_254_740_993_u64),
            json!(9_007_199_254_740_992.0)
        ));
        assert!(of(
            json!(9_007_199_254_740_992_u64),
            json!(9_007_199_254_740_992.0)
        ));
        assert!(!of(json!(1), json!(1.5)));
        assert!(of(json!(0.1), json!(0.1)));
    }

    #[test]
    fn what_was_not_compared_is_never_the_same() {
        let inconclusive = |a: &tempfile::TempDir, b: &tempfile::TempDir, why: &str| {
            let all = of(a, b, &[]);
            assert_eq!(
                (all.verdict, all.exit_code()),
                (Verdict::Inconclusive, 2),
                "{why}"
            );
            let shown = all.render_markdown();
            assert!(shown.contains(why), "{shown}");
        };
        // Both stopped at the same step, and nobody knows what comes after it.
        let same = body(json!({ "a": 1 }));
        let (fails, passes) = (run("Fail", &same), passed(&same));
        inconclusive(&fails, &fails, "neither run passed, so nothing after 'get'");
        inconclusive(&passes, &fails, "the run in B did not pass");
        let empty = passed(&[("log", "log", json!({ "lines": 1 }))]);
        inconclusive(&empty, &empty, "no step of it asks a service");
        let html = |end: &str| {
            let preview = format!("<html>{end}");
            passed(&body(
                json!({ "bytes": 900, "content_type": "text/html", "preview": preview }),
            ))
        };
        inconclusive(&html("…"), &html("…"), "did not answer JSON");
        assert_eq!(of(&html(""), &html(""), &[]).verdict, Verdict::Same);
        // The same beginning, and something else that may be different.
        let typed = |kind: &str| {
            passed(&body(
                json!({ "bytes": 900, "content_type": kind, "preview": "<html>…" }),
            ))
        };
        let all = of(&typed("text/html"), &typed("text/plain"), &["content_type"]);
        assert_eq!(all.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn a_secret_and_an_ignore_that_finds_nothing_are_said() {
        let run = passed(&body(
            json!({ "token": REDACTED, "meta": { "id": 1 }, "id": 2 }),
        ));
        let other = passed(&body(
            json!({ "token": REDACTED, "meta": { "id": 7 }, "id": 2 }),
        ));
        let all = of(&run, &other, &["meta.id", "nmae"]);
        assert_eq!(all.verdict, Verdict::Same);
        let shown = all.render_markdown();
        assert!(
            shown.contains("a secret, not compared: 'get': body.token"),
            "{shown}"
        );
        assert!(
            shown.contains("`--ignore nmae` left nothing out"),
            "{shown}"
        );
        assert!(
            shown.contains("`--ignore meta.id` left 1 values out"),
            "{shown}"
        );
    }

    #[test]
    fn two_versions_of_a_spec_are_not_compared() {
        let a = passed(&[("one", "sql", json!({ "rows": [] }))]);
        let b = passed(&[("two", "sql", json!({ "rows": [] }))]);
        let why = compare(a.path(), b.path(), &[]).unwrap_err();
        assert!(format!("{why:#}").contains("different versions"), "{why:#}");
        // One more step at the end of it, also when that is where the other run stopped.
        let rows = |name| (name, "sql", json!({ "rows": [] }));
        let longer = [rows("one"), rows("last")];
        for longer in [passed(&longer), run("Fail", &longer)] {
            for (a, b) in [(&a, &longer), (&longer, &a)] {
                let why = format!("{:#}", compare(a.path(), b.path(), &[]).unwrap_err());
                assert!(why.contains("different versions"), "{why}");
            }
        }
        let nothing = tempfile::tempdir().unwrap();
        assert!(compare(a.path(), nothing.path(), &[]).is_err());
    }
}
