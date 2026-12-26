use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;

use super::manifest::{Check, glob_match};
use super::report::{ItemStatus, judge};
use super::runner::{Actual, BudgetKind, interpret};
use super::*;

const COUNTER: &str = r#"---- MODULE Counter ----
EXTENDS Naturals
VARIABLE n
Init == n = 0
Inc == n < 3 /\ n' = n + 1
Next == Inc \/ (n = 3 /\ UNCHANGED n)
Spec == Init /\ [][Next]_n
Small == n <= 5
Tiny == n <= 1
Tiny2 == n <= 2
====
"#;

fn cfg_for(invariant: &str) -> String {
    format!("SPECIFICATION Spec\nINVARIANT {invariant}\n")
}

/// A folder with `Counter.tla` and one configuration per invariant.
fn workspace() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("Counter.tla"), COUNTER).unwrap();
    for inv in ["Small", "Tiny", "Tiny2"] {
        std::fs::write(dir.path().join(format!("{inv}.cfg")), cfg_for(inv)).unwrap();
    }
    dir
}

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

fn options() -> CheckOptions {
    CheckOptions {
        jobs: 1,
        ..CheckOptions::default()
    }
}

fn status_of(output: &CheckOutput, name: &str) -> ItemStatus {
    output
        .checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no check named {name}"))
        .status
}

#[test]
fn a_manifest_reads_pass_and_violates_and_inherits_defaults() {
    let dir = workspace();
    let path = write(
        dir.path(),
        "checks.yaml",
        "version: 1\ndefaults:\n  timeout_s: 30\n  max_states: 1000\nchecks:\n  - name: holds\n    spec: Counter.tla\n    cfg: Small.cfg\n    expect: pass\n    tags: [smoke]\n  - name: caught\n    spec: Counter.tla\n    cfg: Tiny.cfg\n    max_states: 10\n    expect:\n      violates: Tiny\n",
    );
    let (_, checks) = Manifest::load(&path).unwrap();
    assert_eq!(checks[0].expect, Expect::Pass);
    assert_eq!(checks[1].expect, Expect::Violates("Tiny".into()));
    assert_eq!(checks[0].timeout, Some(Duration::from_secs(30)));
    assert_eq!(checks[0].max_states, Some(1000));
    assert_eq!(checks[1].max_states, Some(10));
    assert_eq!(checks[0].spec, dir.path().join("Counter.tla"));
    assert!(!checks[0].deadlock);
}

#[test]
fn a_manifest_without_cfg_uses_the_cfg_next_to_the_spec() {
    let dir = workspace();
    let path = write(
        dir.path(),
        "checks.yaml",
        "version: 1\nchecks:\n  - name: a\n    spec: Counter.tla\n    expect: pass\n",
    );
    let (_, checks) = Manifest::load(&path).unwrap();
    assert_eq!(checks[0].cfg, dir.path().join("Counter.cfg"));
}

#[test]
fn a_bad_manifest_is_refused_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let load = |body: &str| {
        let path = write(dir.path(), "m.yaml", body);
        Manifest::load(&path).unwrap_err().to_string()
            + &format!("{:#}", Manifest::load(&path).unwrap_err())
    };
    let entry = |extra: &str| format!("version: 1\nchecks:\n  - name: a\n    spec: A.tla\n{extra}");
    assert!(load(&entry("    expect: sometimes\n")).contains("`pass`"));
    assert!(load(&entry("    expect: pass\n    bogus: 1\n")).contains("bogus"));
    assert!(
        load("version: 2\nchecks:\n  - name: a\n    spec: A.tla\n    expect: pass\n")
            .contains("version 2")
    );
    assert!(load("version: 1\nchecks: []\n").contains("no checks"));
    assert!(
        load("version: 1\nchecks:\n  - {name: a, spec: A.tla, expect: pass}\n  - {name: a, spec: B.tla, expect: pass}\n")
            .contains("duplicate check name 'a'")
    );
    assert!(
        load("version: 1\nchecks:\n  - {name: 'a b', spec: A.tla, expect: pass}\n")
            .contains("invalid check name")
    );
    assert!(
        load("version: 1\nchecks:\n  - {name: a, spec: A.txt, expect: pass}\n")
            .contains("not a .tla file")
    );
    assert!(
        load("version: 1\nchecks:\n  - name: a\n    spec: A.tla\n    expect: {violates: 'x y'}\n")
            .contains("not a TLA+ identifier")
    );
    assert!(
        load("version: 1\nchecks:\n  - {name: a, spec: A.tla, expect: pass, timeout_s: 0}\n")
            .contains("timeout_s must be at least 1")
    );
}

#[test]
fn glob_matches_literals_and_stars() {
    assert!(glob_match("pix", "pix"));
    assert!(!glob_match("pix", "pix2"));
    assert!(glob_match("cv-*", "cv-worker"));
    assert!(glob_match("*-regression-*", "cv-regression-x"));
    assert!(glob_match("*", "anything"));
    assert!(glob_match("a*b*c", "aXXbYYc"));
    assert!(!glob_match("a*b*c", "aXXcYYb"));
    assert!(!glob_match("ab*ba", "aba"));
    assert!(!glob_match("*-ok", "a-bug1"));
    assert!(!glob_match("a*", "ba"));
}

fn check(name: &str, dir: &str, expect: Expect, tags: &[&str]) -> Check {
    Check {
        name: name.into(),
        spec: format!("{dir}/{name}.tla").into(),
        cfg: format!("{dir}/{name}.cfg").into(),
        spec_label: format!("{dir}/{name}.tla"),
        cfg_label: format!("{dir}/{name}.cfg"),
        dir: dir.into(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        expect,
        timeout: None,
        max_states: None,
        deadlock: false,
        workers: None,
        model: Model::Files,
    }
}

fn sample() -> Vec<Check> {
    let v = || Expect::Violates("Inv".into());
    vec![
        check("a-ok", "pay", Expect::Pass, &["heavy"]),
        check("a-bug1", "pay", v(), &[]),
        check("b-ok", "cv", Expect::Pass, &[]),
        check("b-bug1", "cv", v(), &["slow"]),
        check("c-ok", "cv", Expect::Pass, &[]),
        check("c-bug1", "pay", v(), &[]),
        check("d-ok", "pay", Expect::Pass, &[]),
    ]
}

fn names(checks: &[Check]) -> Vec<&str> {
    checks.iter().map(|c| c.name.as_str()).collect()
}

#[test]
fn selection_by_name_tag_and_folder() {
    let pick = |sel: Selection| {
        select(sample(), &sel).map(|c| c.into_iter().map(|c| c.name).collect::<Vec<_>>())
    };
    assert_eq!(
        pick(Selection {
            names: vec!["*-bug1".into()],
            ..Selection::default()
        })
        .unwrap(),
        ["a-bug1", "b-bug1", "c-bug1"]
    );
    assert_eq!(
        pick(Selection {
            tags: vec!["heavy".into()],
            ..Selection::default()
        })
        .unwrap(),
        ["a-ok"]
    );
    assert_eq!(
        pick(Selection {
            exclude_tags: vec!["heavy".into(), "slow".into()],
            ..Selection::default()
        })
        .unwrap(),
        ["a-bug1", "b-ok", "c-ok", "c-bug1", "d-ok"]
    );
    assert_eq!(
        pick(Selection {
            dirs: vec!["cv/".into()],
            ..Selection::default()
        })
        .unwrap(),
        ["b-ok", "b-bug1", "c-ok"]
    );
    assert_eq!(
        pick(Selection {
            dirs: vec!["pay".into()],
            exclude_tags: vec!["heavy".into()],
            names: vec!["*-ok".into()],
            ..Selection::default()
        })
        .unwrap(),
        ["d-ok"]
    );
}

#[test]
fn a_selector_that_matches_nothing_is_an_error() {
    for sel in [
        Selection {
            names: vec!["nope".into()],
            ..Selection::default()
        },
        Selection {
            tags: vec!["nope".into()],
            ..Selection::default()
        },
        Selection {
            dirs: vec!["nope".into()],
            ..Selection::default()
        },
        Selection {
            tags: vec!["heavy".into()],
            names: vec!["b-*".into()],
            ..Selection::default()
        },
    ] {
        assert!(select(sample(), &sel).is_err(), "{sel:?}");
    }
}

#[test]
fn shards_partition_the_selection_deterministically() {
    let n = 3;
    let mut seen: Vec<String> = Vec::new();
    for k in 1..=n {
        let sel = Selection {
            shard: Some(Shard { k, n }),
            ..Selection::default()
        };
        let first = select(sample(), &sel).unwrap();
        let again = select(sample(), &sel).unwrap();
        assert_eq!(names(&first), names(&again));
        seen.extend(first.into_iter().map(|c| c.name));
    }
    seen.sort();
    let mut all: Vec<String> = sample().into_iter().map(|c| c.name).collect();
    all.sort();
    assert_eq!(seen, all, "every check lands in exactly one shard");
    // pass-expecting checks are dealt first, violations continue the rotation:
    let one = select(
        sample(),
        &Selection {
            shard: Some(Shard { k: 1, n: 2 }),
            ..Selection::default()
        },
    )
    .unwrap();
    assert_eq!(names(&one), ["a-ok", "a-bug1", "c-ok", "c-bug1"]);
}

#[test]
fn shard_syntax_is_checked() {
    assert_eq!(Shard::parse("2/8").unwrap(), Shard { k: 2, n: 8 });
    for bad in ["0/3", "4/3", "1/0", "x", "1/", "/2", "1-2", "-1/2"] {
        assert!(Shard::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn judging_holds_each_result_against_the_expectation() {
    let viol = |n: &str| Actual::Violates {
        kind: "invariant".into(),
        name: n.into(),
    };
    let want = Expect::Violates("A".into());
    let status = |e: &Expect, a: &Actual| judge(e, a, 7).0;
    assert_eq!(status(&Expect::Pass, &Actual::Pass), ItemStatus::Ok);
    assert_eq!(status(&Expect::Pass, &viol("A")), ItemStatus::Unexpected);
    assert_eq!(status(&want, &viol("A")), ItemStatus::Ok);
    assert_eq!(status(&want, &viol("B")), ItemStatus::Unexpected);
    assert_eq!(status(&want, &Actual::Pass), ItemStatus::Unexpected);
    assert!(
        judge(&want, &Actual::Pass, 7)
            .1
            .contains("no longer catches")
    );
    assert_eq!(
        status(&want, &Actual::Error("boom".into())),
        ItemStatus::Unexpected
    );
    for expect in [&Expect::Pass, &want] {
        assert_eq!(
            status(expect, &Actual::Budget(BudgetKind::Timeout)),
            ItemStatus::Budget
        );
        assert_eq!(
            status(expect, &Actual::Invalid("x".into())),
            ItemStatus::Invalid
        );
    }
}

#[test]
fn the_checkers_json_line_becomes_a_verdict_and_an_ordered_trace() {
    let ok = interpret(
        "noise\n{\"status\":\"ok\",\"generated\":9,\"distinct\":5,\"queue\":0,\"depth\":3}\n",
        0,
        None,
        None,
    );
    assert_eq!(ok.actual, Actual::Pass);
    assert_eq!((ok.distinct, ok.generated, ok.depth), (5, 9, 3));

    let violated = interpret(
        "{\"status\":\"invariant\",\"name\":\"Inv\",\"distinct\":2,\"generated\":2,\"queue\":0,\"depth\":2,\"trace\":[{\"action\":null,\"state\":{\"z\":\"0\",\"a\":\"1\"}},{\"action\":\"Step\",\"state\":{\"z\":\"1\",\"a\":\"1\"}}]}\n",
        12,
        None,
        None,
    );
    assert_eq!(
        violated.actual,
        Actual::Violates {
            kind: "invariant".into(),
            name: "Inv".into()
        }
    );
    assert_eq!(violated.trace.len(), 2);
    assert_eq!(violated.trace[0].action, None);
    assert_eq!(violated.trace[1].action.as_deref(), Some("Step"));
    let vars: Vec<&str> = violated.trace[0]
        .state
        .0
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();
    assert_eq!(vars, ["z", "a"], "variables stay in the checker's order");

    let deadlock = interpret("{\"status\":\"deadlock\"}", 11, None, None);
    assert_eq!(
        deadlock.actual,
        Actual::Violates {
            kind: "deadlock".into(),
            name: "Deadlock".into()
        }
    );
    let live = interpret(
        "{\"status\":\"liveness\",\"name\":\"Done\"}",
        13,
        None,
        None,
    );
    assert_eq!(
        live.actual,
        Actual::Violates {
            kind: "property".into(),
            name: "Done".into()
        }
    );
    let setup = interpret(
        "{\"status\":\"setup-error\",\"kind\":\"parse\",\"message\":\"bad\"}",
        150,
        None,
        None,
    );
    assert_eq!(setup.actual, Actual::Invalid("bad".into()));
    let cut = interpret(
        "{\"status\":\"cancelled\"}",
        255,
        Some(BudgetKind::MaxStates),
        None,
    );
    assert_eq!(cut.actual, Actual::Budget(BudgetKind::MaxStates));
    let eval = interpret(
        "{\"status\":\"error\",\"message\":\"boom\"}",
        255,
        None,
        None,
    );
    assert_eq!(eval.actual, Actual::Error("boom".into()));
    assert!(matches!(
        interpret("", 1, None, None).actual,
        Actual::Error(_)
    ));
    assert!(matches!(
        interpret("{not json", 1, None, None).actual,
        Actual::Error(_)
    ));
}

#[test]
fn a_single_model_that_holds_exits_zero() {
    let dir = workspace();
    let out = run_single(
        &dir.path().join("Counter.tla"),
        Some(&dir.path().join("Small.cfg")),
        &options(),
    )
    .unwrap();
    assert_eq!(out.exit_code(), 0);
    assert_eq!((out.total, out.ok), (1, 1));
    assert_eq!(out.checks[0].distinct_states, 4);
    assert!(out.checks[0].trace.is_none());
}

#[test]
fn a_single_model_that_is_violated_prints_the_counterexample_and_exits_one() {
    let dir = workspace();
    let out = run_single(
        &dir.path().join("Counter.tla"),
        Some(&dir.path().join("Tiny.cfg")),
        &options(),
    )
    .unwrap();
    assert_eq!(out.exit_code(), 1);
    let item = &out.checks[0];
    assert_eq!(item.actual.invariant.as_deref(), Some("Tiny"));
    let trace = item.trace.as_ref().expect("a single model keeps its trace");
    assert_eq!(trace.len(), 3);
    assert_eq!(trace[0].state.0, [("n".to_string(), "0".to_string())]);
    assert_eq!(trace[2].state.0, [("n".to_string(), "2".to_string())]);
    assert_eq!(trace[2].action.as_deref(), Some("Inc"));
    let md = out.render_markdown();
    assert!(md.contains("State 1: Initial state"), "{md}");
    assert!(md.contains("State 3: Action Inc"), "{md}");
    assert!(md.contains("  n = 2"), "{md}");
}

fn manifest_with(dir: &Path, checks: &str) -> PathBuf {
    write(
        dir,
        "checks.yaml",
        &format!("version: 1\nchecks:\n{checks}"),
    )
}

#[test]
fn a_manifest_met_in_both_directions_exits_zero_and_keeps_no_trace() {
    let dir = workspace();
    let path = manifest_with(
        dir.path(),
        "  - {name: holds, spec: Counter.tla, cfg: Small.cfg, expect: pass}\n  - name: caught\n    spec: Counter.tla\n    cfg: Tiny.cfg\n    expect: {violates: Tiny}\n",
    );
    let out = run_manifest(&path, &options()).unwrap();
    assert_eq!(out.exit_code(), 0, "{:?}", out.checks);
    assert_eq!(out.ok, 2);
    let caught = out.checks.iter().find(|c| c.name == "caught").unwrap();
    assert_eq!(caught.trace_len, 3);
    assert!(
        caught.trace.is_none(),
        "an expected violation reports only its length"
    );
}

#[test]
fn a_model_that_stopped_catching_its_bug_fails() {
    let dir = workspace();
    let path = manifest_with(
        dir.path(),
        "  - name: lost-it\n    spec: Counter.tla\n    cfg: Small.cfg\n    expect: {violates: Tiny}\n  - name: other\n    spec: Counter.tla\n    cfg: Tiny.cfg\n    expect: {violates: Tiny2}\n  - {name: regressed, spec: Counter.tla, cfg: Tiny2.cfg, expect: pass}\n",
    );
    let out = run_manifest(&path, &options()).unwrap();
    assert_eq!(out.exit_code(), 1);
    assert_eq!(out.unexpected, 3);
    assert!(out.checks[0].message.contains("no longer catches"));
    assert!(
        out.checks[1].message.contains("violates Tiny"),
        "{}",
        out.checks[1].message
    );
    assert!(
        out.checks[2].trace.is_some(),
        "an unexpected violation keeps its trace"
    );
    assert!(out.render_markdown().contains("Needs attention"));
}

#[test]
fn a_state_limit_is_inconclusive_never_a_pass() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "Big.tla",
        "---- MODULE Big ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = x + 1\nSpec == Init /\\ [][Next]_x\nInv == x >= 0\n====\n",
    );
    write(dir.path(), "Big.cfg", "SPECIFICATION Spec\nINVARIANT Inv\n");
    let path = manifest_with(
        dir.path(),
        "  - {name: big, spec: Big.tla, expect: pass, max_states: 5000}\n",
    );
    let out = run_manifest(&path, &options()).unwrap();
    assert_eq!(out.exit_code(), 2);
    assert_eq!(out.budget, 1);
    assert_eq!(out.checks[0].actual.budget, Some("max_states"));
    assert!(out.checks[0].distinct_states > 5000);

    // The same stop through the time limit.
    let slow = manifest_with(dir.path(), "  - {name: big, spec: Big.tla, expect: pass}\n");
    let out = run_manifest(
        &slow,
        &CheckOptions {
            timeout_s: Some(1),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(out.exit_code(), 2);
    assert_eq!(out.checks[0].actual.budget, Some("timeout"));
}

#[test]
fn a_missing_or_unparsable_input_is_invalid() {
    let dir = workspace();
    write(
        dir.path(),
        "Broken.tla",
        "---- MODULE Broken ----\nVARIABLE x\nInit == x = = 1\n====\n",
    );
    write(dir.path(), "Broken.cfg", "SPECIFICATION Spec\n");
    write(dir.path(), "BadCfg.cfg", "THIS IS NOT A CONFIG ((\n");
    let path = manifest_with(
        dir.path(),
        "  - {name: no-spec, spec: Nope.tla, expect: pass}\n  - {name: no-cfg, spec: Counter.tla, cfg: Nope.cfg, expect: pass}\n  - {name: parse, spec: Broken.tla, expect: pass}\n  - {name: cfg, spec: Counter.tla, cfg: BadCfg.cfg, expect: pass}\n",
    );
    let out = run_manifest(&path, &options()).unwrap();
    assert_eq!(out.exit_code(), 3, "{:#?}", out.checks);
    for name in ["no-spec", "no-cfg", "parse", "cfg"] {
        assert_eq!(status_of(&out, name), ItemStatus::Invalid, "{name}");
    }
}

#[test]
fn invalid_input_outranks_a_mismatch_which_outranks_a_limit() {
    let mut out = run_single(Path::new("/nonexistent/Nope.tla"), None, &options()).unwrap();
    assert_eq!(out.exit_code(), 3);
    out.unexpected = 1;
    out.invalid = 0;
    out.budget = 1;
    assert_eq!(out.exit_code(), 1);
    out.unexpected = 0;
    assert_eq!(out.exit_code(), 2);
    out.budget = 0;
    out.not_run = 0;
    assert_eq!(out.exit_code(), 0);
}

#[test]
fn the_total_budget_leaves_the_rest_not_run() {
    let dir = workspace();
    let path = manifest_with(
        dir.path(),
        "  - {name: one, spec: Counter.tla, cfg: Small.cfg, expect: pass}\n  - {name: two, spec: Counter.tla, cfg: Small.cfg, expect: pass}\n",
    );
    let out = run_manifest(
        &path,
        &CheckOptions {
            budget_override: Some(Duration::ZERO),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(out.not_run, 2);
    assert_eq!(out.exit_code(), 2);
    assert_eq!(out.checks[0].status, ItemStatus::NotRun);
}

#[test]
fn jobs_in_parallel_give_the_same_report_as_one_at_a_time() {
    let dir = workspace();
    let path = manifest_with(
        dir.path(),
        "  - {name: a, spec: Counter.tla, cfg: Small.cfg, expect: pass}\n  - {name: b, spec: Counter.tla, cfg: Tiny.cfg, expect: {violates: Tiny}}\n  - {name: c, spec: Counter.tla, cfg: Tiny2.cfg, expect: {violates: Tiny2}}\n  - {name: d, spec: Counter.tla, cfg: Small.cfg, expect: {violates: Tiny}}\n",
    );
    let summary = |jobs: usize| {
        let out = run_manifest(&path, &CheckOptions { jobs, ..options() }).unwrap();
        (
            out.exit_code(),
            out.checks
                .iter()
                .map(|c| (c.name.clone(), c.status, c.distinct_states, c.trace_len))
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(summary(1), summary(3));
    assert_eq!(summary(1).0, 1);
}

#[test]
fn deadlock_is_a_violation_only_when_asked() {
    let dir = workspace();
    write(
        dir.path(),
        "Stuck.tla",
        "---- MODULE Stuck ----\nEXTENDS Naturals\nVARIABLE n\nInit == n = 0\nNext == n < 2 /\\ n' = n + 1\nSpec == Init /\\ [][Next]_n\nInv == n <= 5\n====\n",
    );
    write(
        dir.path(),
        "Stuck.cfg",
        "SPECIFICATION Spec\nINVARIANT Inv\n",
    );
    let stuck = dir.path().join("Stuck.tla");
    assert_eq!(run_single(&stuck, None, &options()).unwrap().exit_code(), 0);
    let strict = CheckOptions {
        deadlock: true,
        ..options()
    };
    let out = run_single(&stuck, None, &strict).unwrap();
    assert_eq!(out.exit_code(), 1);
    assert_eq!(out.checks[0].actual.kind.as_deref(), Some("deadlock"));
}

#[test]
fn reports_are_written_redacted_and_markdown_stays_under_the_ceiling() {
    let dir = workspace();
    let out_dir = dir.path().join("out");
    let path = manifest_with(
        dir.path(),
        "  - {name: holds, spec: Counter.tla, cfg: Small.cfg, expect: pass}\n",
    );
    let mut out = run_manifest(&path, &options()).unwrap();
    out.out_dir = Some(out_dir.clone());
    write_outputs(&out_dir, &out).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out_dir.join("check.json")).unwrap())
            .unwrap();
    assert_eq!(json["ok"], 1);
    assert_eq!(json["checks"][0]["expect"], "pass");
    assert!(
        std::fs::read_to_string(out_dir.join("check.md"))
            .unwrap()
            .contains("# Anabasis Check Report")
    );

    // A secret-shaped value in a trace is scrubbed from both outputs.
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let mut item = out.checks[0].clone();
    item.status = ItemStatus::Unexpected;
    item.trace = Some(vec![TraceStep {
        action: None,
        state: super::runner::Vars(vec![("token".into(), format!("\"{jwt}\""))]),
    }]);
    out.checks = vec![item; 400];
    assert!(!out.render_markdown().contains(jwt));
    assert!(!serialize_redacted_json(&out).unwrap().contains(jwt));
    assert!(out.render_markdown().chars().count() <= report_ceiling());
}

fn report_ceiling() -> usize {
    super::report::MAX_CHECK_MARKDOWN_CHARS
}

#[test]
fn a_pair_of_checks_lands_one_per_shard() {
    let pair = || {
        vec![
            check("p", "d", Expect::Pass, &[]),
            check("v", "d", Expect::Violates("Inv".into()), &[]),
        ]
    };
    let shard = |k| {
        let sel = Selection {
            shard: Some(Shard { k, n: 2 }),
            ..Selection::default()
        };
        select(pair(), &sel)
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (shard(1), shard(2)),
        (vec!["p".to_string()], vec!["v".to_string()])
    );
}

#[test]
fn a_limit_that_fires_while_the_model_is_built_is_a_limit_not_invalid_input() {
    let r = interpret(
        "{\"status\":\"setup-error\",\"kind\":\"parse\",\"message\":\"the run was cancelled\"}",
        150,
        Some(BudgetKind::Timeout),
        None,
    );
    assert_eq!(r.actual, Actual::Budget(BudgetKind::Timeout));
}

#[test]
fn an_expect_with_an_unknown_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        dir.path(),
        "m.yaml",
        "version: 1\nchecks:\n  - name: a\n    spec: A.tla\n    expect: {violates: Inv, extra: 1}\n",
    );
    assert!(Manifest::load(&path).is_err());
}

#[test]
fn runaway_recursion_in_a_spec_is_an_error_not_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "Deep.tla",
        "---- MODULE Deep ----\nEXTENDS Naturals\nVARIABLE x\nRECURSIVE F(_)\nF(n) == F(n + 1)\nInit == x = F(0)\nNext == x' = x\nSpec == Init /\\ [][Next]_x\nInv == TRUE\n====\n",
    );
    write(
        dir.path(),
        "Deep.cfg",
        "SPECIFICATION Spec\nINVARIANT Inv\n",
    );
    let out = run_single(&dir.path().join("Deep.tla"), None, &options()).unwrap();
    assert_eq!(out.exit_code(), 1, "{:?}", out.checks[0]);
    assert_eq!(out.checks[0].actual.verdict, "error");
}

#[test]
fn a_secret_named_variable_is_hidden_in_the_markdown_too() {
    let dir = workspace();
    let path = manifest_with(
        dir.path(),
        "  - {name: holds, spec: Counter.tla, cfg: Small.cfg, expect: pass}\n",
    );
    let mut out = run_manifest(&path, &options()).unwrap();
    let mut item = out.checks[0].clone();
    item.status = ItemStatus::Unexpected;
    item.trace = Some(vec![TraceStep {
        action: None,
        state: super::runner::Vars(vec![("password".into(), "hunter2-plain".into())]),
    }]);
    out.checks = vec![item];
    assert!(!out.render_markdown().contains("hunter2-plain"));
    assert!(
        !serialize_redacted_json(&out)
            .unwrap()
            .contains("hunter2-plain")
    );
}

#[test]
fn a_run_past_a_limit_has_no_verdict_whatever_it_printed() {
    let violated = "{\"status\":\"invariant\",\"name\":\"Inv\",\"distinct\":12,\"trace\":[{\"action\":null,\"state\":{\"x\":\"0\"}}]}";
    let passed = "{\"status\":\"ok\",\"distinct\":12}";
    for line in [violated, passed] {
        // Stopped: an evaluation that failed because of it may have decided the rest.
        let r = interpret(line, 0, Some(BudgetKind::Timeout), None);
        assert_eq!(r.actual, Actual::Budget(BudgetKind::Timeout));
        assert!(r.trace.is_empty());
        // Finished past the limit before anyone looked.
        let r = interpret(line, 0, None, Some(11));
        assert_eq!(r.actual, Actual::Budget(BudgetKind::MaxStates));
        // Exactly at the limit.
        let r = interpret(line, 0, None, Some(12));
        assert!(!matches!(r.actual, Actual::Budget(_)), "{:?}", r.actual);
    }
}

/// Three counters that move apart: levels of thousands of states, over a
/// million in all, enough for the workers to take them. `Low` and `Sum` are first broken in the
/// same level, by different states.
const GRID: &str = r#"---- MODULE Grid ----
EXTENDS Naturals
VARIABLES x, y, z
vars == <<x, y, z>>
Max == 110
Init == x = 0 /\ y = 0 /\ z = 0
IncX == x < Max /\ x' = x + 1 /\ UNCHANGED <<y, z>>
IncY == y < Max /\ y' = y + 1 /\ UNCHANGED <<x, z>>
IncZ == z < Max /\ z' = z + 1 /\ UNCHANGED <<x, y>>
Next == IncX \/ IncY \/ IncZ
Spec == Init /\ [][Next]_vars
Holds == x <= Max /\ y <= Max /\ z <= Max
Low == ~(z = 90 /\ x = 0)
Sum == x + y + z < 90
====
"#;

fn grid(invariants: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "Grid.tla", GRID);
    write(
        dir.path(),
        "Grid.cfg",
        &format!("SPECIFICATION Spec\nINVARIANTS {invariants}\n"),
    );
    dir
}

fn run_grid(dir: &TempDir, limits: Limits) -> RunResult {
    run_model(
        &dir.path().join("Grid.tla"),
        &dir.path().join("Grid.cfg"),
        limits,
    )
}

#[test]
fn the_state_limit_stops_a_search_with_any_number_of_workers() {
    let dir = grid("Holds");
    for workers in [1, 2, 4] {
        let r = run_grid(
            &dir,
            Limits {
                max_states: Some(60_000),
                workers,
                ..Limits::default()
            },
        );
        assert_eq!(
            r.actual,
            Actual::Budget(BudgetKind::MaxStates),
            "{workers} workers"
        );
        // Close to the limit: a level is not finished just because it was started.
        assert!(
            (60_001..90_000).contains(&r.distinct),
            "{workers} workers: {} states",
            r.distinct
        );
    }
}

#[test]
fn the_time_limit_stops_a_search_with_any_number_of_workers() {
    // Endless, with levels that keep growing.
    let dir = grid("Holds");
    let endless = GRID.replace("Max == 110", "Max == 1000000");
    write(dir.path(), "Grid.tla", &endless);
    for workers in [1, 2, 4] {
        let started = Instant::now();
        let r = run_grid(
            &dir,
            Limits {
                timeout: Some(Duration::from_secs(1)),
                workers,
                ..Limits::default()
            },
        );
        assert_eq!(
            r.actual,
            Actual::Budget(BudgetKind::Timeout),
            "{workers} workers"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{workers} workers took {:?}",
            started.elapsed()
        );
    }
}

/// One state whose only step tries 10^12 combinations: no level ends, and no
/// state is finished, before the limit has to act.
#[test]
fn the_time_limit_stops_inside_one_state() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "Grid.tla",
        "---- MODULE Grid ----\nEXTENDS Naturals\nVARIABLE x\nInit == x \\in 0..99\nNext == \\E a, b, c, d \\in 1..1000 : a + b + c + d = x /\\ x' = a\nSpec == Init /\\ [][Next]_x\n====\n",
    );
    write(dir.path(), "Grid.cfg", "SPECIFICATION Spec\n");
    for workers in [1, 4] {
        let started = Instant::now();
        let r = run_grid(
            &dir,
            Limits {
                timeout: Some(Duration::from_secs(1)),
                workers,
                ..Limits::default()
            },
        );
        assert_eq!(r.actual, Actual::Budget(BudgetKind::Timeout));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}

#[test]
fn the_result_does_not_depend_on_the_number_of_workers() {
    for invariants in ["Holds", "Low Sum", "Sum Low", "Holds Low"] {
        let dir = grid(invariants);
        let result = |workers| {
            let r = run_grid(
                &dir,
                Limits {
                    workers,
                    ..Limits::default()
                },
            );
            (r.actual, r.distinct, r.generated, r.depth, r.trace)
        };
        let one = result(1);
        for workers in [2, 4] {
            assert_eq!(one, result(workers), "{invariants}, {workers} workers");
        }
    }
    // With a limit too: past it there is no verdict, before it the verdict is the same.
    let dir = grid("Low Sum");
    let at = run_grid(&dir, Limits::default()).distinct;
    for workers in [1, 2, 4] {
        let limited = |max| {
            run_grid(
                &dir,
                Limits {
                    max_states: Some(max),
                    workers,
                    ..Limits::default()
                },
            )
            .actual
        };
        assert!(matches!(limited(at), Actual::Violates { .. }));
        assert_eq!(limited(at - 1), Actual::Budget(BudgetKind::MaxStates));
    }
}

#[test]
fn workers_are_shared_by_the_jobs_and_capped_by_the_manifest() {
    let dir = workspace();
    let path = manifest_with(
        dir.path(),
        "  - {name: a, spec: Counter.tla, cfg: Small.cfg, expect: pass}\n  - {name: b, spec: Counter.tla, cfg: Small.cfg, expect: pass, workers: 2}\n",
    );
    let out = run_manifest(
        &path,
        &CheckOptions {
            workers: Some(3),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(out.workers, 3);
    assert_eq!((out.checks[0].workers, out.checks[1].workers), (3, 2));
    let none = CheckOptions {
        workers: Some(0),
        ..options()
    };
    let err = run_manifest(&path, &none).unwrap_err();
    assert!(err.to_string().contains("--workers must be at least 1"));
    let zero = manifest_with(
        dir.path(),
        "  - {name: a, spec: Counter.tla, cfg: Small.cfg, expect: pass, workers: 0}\n",
    );
    let err = run_manifest(&zero, &options()).unwrap_err();
    assert!(
        format!("{err:#}").contains("workers must be at least 1"),
        "{err:#}"
    );
}

/// Two runs may write the generated model of a flow file at the same time, so
/// what is checked is never read back from the disk. Nor is what it extends.
#[test]
fn a_model_given_as_text_is_not_read_from_the_disk() {
    let limits = Limits {
        workers: 2,
        ..Limits::default()
    };
    let more = "---- MODULE More ----\nEXTENDS Counter\nTiny3 == n <= 1\n====\n";
    let counter = ("Counter.tla".to_string(), COUNTER.to_string());
    let more = ("More.tla".to_string(), more.to_string());
    for (modules, rule) in [
        (vec![counter.clone()], "Tiny"),
        (vec![more, counter], "Tiny3"),
    ] {
        let result = run_text(modules, &cfg_for(rule), limits);
        let wanted = Actual::Violates {
            kind: "invariant".into(),
            name: rule.into(),
        };
        assert_eq!(result.actual, wanted, "{rule}");
    }
}

#[test]
fn wide_unchanged_const_fold_and_quick_order_guards_preserve_semantics() {
    // 70 variables (>32 and >64) with constant-folded IF/AND/OR branches and
    // integer order guards (`>`, `<=`, `<`, `>=`) in both 1 and 4 workers.
    let vars: Vec<String> = (0..70).map(|i| format!("v{i}")).collect();
    let var_list = vars.join(", ");
    let init_rest = (1..70)
        .map(|i| format!("v{i} = 0"))
        .collect::<Vec<_>>()
        .join(" /\\ ");
    let unchanged_except_0 = (1..70)
        .map(|i| format!("v{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let unchanged_except_69 = (0..69)
        .map(|i| format!("v{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let spec = format!(
        r#"---- MODULE Wide70 ----
EXTENDS Naturals
CONSTANTS MutantOn, DeadBranch
VARIABLES {var_list}
vars == <<{var_list}>>
Init == v0 = 0 /\ {init_rest}
Inc0 ==
    /\ v0 < 3
    /\ v0 >= 0
    /\ IF MutantOn THEN v0' = v0 + 2 ELSE v0' = v0 + 1
    /\ UNCHANGED <<{unchanged_except_0}>>
Inc69 ==
    /\ v0 > 0
    /\ v69 <= 1
    /\ v69' = v69 + 1
    /\ UNCHANGED <<{unchanged_except_69}>>
Dead ==
    /\ DeadBranch
    /\ v0' = 1 \div 0
    /\ UNCHANGED <<{unchanged_except_0}>>
Next == Inc0 \/ Inc69 \/ Dead
Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ WF_vars(Next)
Safe == v0 <= 3 /\ v69 <= 2
LivenessBad == <>(v69 = 9)
====
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let spec_path = write(dir.path(), "Wide70.tla", &spec);
    let cases = [
        (
            "safe.cfg",
            "SPECIFICATION Spec\nCONSTANTS MutantOn = FALSE DeadBranch = FALSE\nINVARIANT Safe\n",
            false,
            Actual::Pass,
            Some(10u64),
        ),
        (
            "mutant.cfg",
            "SPECIFICATION Spec\nCONSTANTS MutantOn = TRUE DeadBranch = FALSE\nINVARIANT Safe\n",
            false,
            Actual::Violates {
                kind: "invariant".into(),
                name: "Safe".into(),
            },
            None,
        ),
        (
            "live.cfg",
            "SPECIFICATION FairSpec\nCONSTANTS MutantOn = FALSE DeadBranch = FALSE\nPROPERTY LivenessBad\n",
            false,
            Actual::Violates {
                kind: "property".into(),
                name: "LivenessBad".into(),
            },
            None,
        ),
        (
            "dead.cfg",
            "SPECIFICATION Spec\nCONSTANTS MutantOn = FALSE DeadBranch = FALSE\n",
            true,
            Actual::Violates {
                kind: "deadlock".into(),
                name: "Deadlock".into(),
            },
            None,
        ),
    ];
    for (cfg_name, cfg_body, check_deadlock, expected, expected_distinct) in cases {
        let cfg_path = write(dir.path(), cfg_name, cfg_body);
        let one = run_model(
            &spec_path,
            &cfg_path,
            Limits {
                check_deadlock,
                workers: 1,
                ..Limits::default()
            },
        );
        assert_eq!(one.actual, expected, "{cfg_name}");
        if let Some(d) = expected_distinct {
            assert_eq!(one.distinct, d, "{cfg_name}");
        }
        let four = run_model(
            &spec_path,
            &cfg_path,
            Limits {
                check_deadlock,
                workers: 4,
                ..Limits::default()
            },
        );
        assert_eq!(
            (four.actual, four.distinct, four.generated, four.depth),
            (one.actual, one.distinct, one.generated, one.depth),
            "{cfg_name}: workers=4 must match workers=1"
        );
    }
}

#[test]
fn action_or_with_true_still_enumerates_both_disjuncts_and_non_int_order_errors() {
    let dir = tempfile::tempdir().unwrap();
    // (1) `TRUE \/ ...` inside an action must NOT fold away the right disjunct.
    let or_spec = r#"---- MODULE OrAct ----
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == (TRUE \/ x' = 2) /\ (x' = 1 \/ x' = 2) /\ x = 0
Spec == Init /\ [][Next]_x
====
"#;
    let p = write(dir.path(), "OrAct.tla", or_spec);
    let c = write(dir.path(), "OrAct.cfg", "SPECIFICATION Spec\n");
    let r = run_model(
        &p,
        &c,
        Limits {
            workers: 1,
            ..Limits::default()
        },
    );
    assert_eq!(r.actual, Actual::Pass);
    assert_eq!(r.distinct, 3);
    // 1 init + 2 from TRUE branch + 1 from x'=2 branch = 4 generated (would be 3 if folded!).
    assert_eq!(r.generated, 4);

    // (2) `TRUE \/ (1 \div 0 = 0)` inside an action must still evaluate and fail, not fold.
    let err_or = r#"---- MODULE OrErr ----
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == (TRUE \/ (1 \div 0 = 0)) /\ x' = x
Spec == Init /\ [][Next]_x
====
"#;
    let p2 = write(dir.path(), "OrErr.tla", err_or);
    let c2 = write(dir.path(), "OrErr.cfg", "SPECIFICATION Spec\n");
    let r2 = run_model(
        &p2,
        &c2,
        Limits {
            workers: 1,
            ..Limits::default()
        },
    );
    assert!(matches!(r2.actual, Actual::Error(_)), "got {:?}", r2.actual);

    // (3) Non-integer value in `<, <=, >, >=` guard must fall back to the plan and error.
    for op in ["<", "<=", ">", ">="] {
        let bad = format!(
            "---- MODULE BadCmp ----\nEXTENDS Naturals\nVARIABLE x\n\
             Init == x = \"str\"\nNext == x {op} 0 /\\ x' = x\nSpec == Init /\\ [][Next]_x\n====\n"
        );
        let bp = write(dir.path(), "BadCmp.tla", &bad);
        let bc = write(dir.path(), "BadCmp.cfg", "SPECIFICATION Spec\n");
        let br = run_model(
            &bp,
            &bc,
            Limits {
                workers: 1,
                ..Limits::default()
            },
        );
        assert!(
            matches!(br.actual, Actual::Error(_)),
            "op `{op}` on string must error, got {:?}",
            br.actual
        );
    }
}

#[test]
fn memory_limit_and_cancellation_never_report_pass() {
    // A passing model must return Budget(MaxMemory) — never Pass — when the
    // process memory ceiling is exceeded, with both 1 and multiple workers.
    let dir = grid("Holds");
    for workers in [1, 4] {
        let r = run_grid(
            &dir,
            Limits {
                max_memory: Some(1),
                workers,
                ..Limits::default()
            },
        );
        assert_eq!(
            r.actual,
            Actual::Budget(BudgetKind::MaxMemory),
            "workers={workers}"
        );
        assert!(r.trace.is_empty());
    }
    // Same guarantee for an immediately expired timeout.
    for workers in [1, 4] {
        let r = run_grid(
            &dir,
            Limits {
                timeout: Some(Duration::ZERO),
                workers,
                ..Limits::default()
            },
        );
        assert_eq!(
            r.actual,
            Actual::Budget(BudgetKind::Timeout),
            "workers={workers}"
        );
    }
    // Cancelling a recorded-graph temporal model (e.g. using TLCGet("level"))
    // mid-level under multiple workers must return Budget, never panic or Pass.
    let live = tempfile::tempdir().unwrap();
    write(
        live.path(),
        "LiveCancel.tla",
        "---- MODULE LiveCancel ----\nEXTENDS Naturals, TLC\nVARIABLES x, y, z\n\
         vars == <<x, y, z>>\n\
         Init == x = 0 /\\ y = 0 /\\ z = 0\n\
         Next == (x < 200 /\\ x' = x + 1 /\\ UNCHANGED <<y, z>>)\n\
              \\/ (y < 200 /\\ y' = y + 1 /\\ UNCHANGED <<x, z>>)\n\
              \\/ (z < 200 /\\ z' = z + 1 /\\ UNCHANGED <<x, y>>)\n\
         Spec == Init /\\ [][Next]_vars /\\ WF_vars(Next)\n\
         Live == <>(x = 200 /\\ y = 200 /\\ z = 200 /\\ TLCGet(\"level\") > 0)\n====\n",
    );
    write(
        live.path(),
        "LiveCancel.cfg",
        "SPECIFICATION Spec\nPROPERTY Live\n",
    );
    for timeout_ms in [50_u64, 150, 300] {
        let r = run_model(
            &live.path().join("LiveCancel.tla"),
            &live.path().join("LiveCancel.cfg"),
            Limits {
                timeout: Some(Duration::from_millis(timeout_ms)),
                workers: 4,
                ..Limits::default()
            },
        );
        assert_eq!(
            r.actual,
            Actual::Budget(BudgetKind::Timeout),
            "recorded-graph cancel at {timeout_ms}ms must return Budget, not panic or Pass"
        );
        assert!(r.trace.is_empty());
    }
}

#[test]
fn invariant_temporal_and_deadlock_verdicts_match_across_workers() {
    let dir = tempfile::tempdir().unwrap();
    let spec = r#"---- MODULE Kinds ----
EXTENDS Naturals
VARIABLES x, y
Init == x = 0 /\ y = 0
Step ==
    \/ (x < 3 /\ x' = x + 1 /\ UNCHANGED y)
    \/ (y < 3 /\ y' = y + 1 /\ UNCHANGED x)
Next == Step
Spec == Init /\ [][Next]_<<x, y>>
FairSpec == Spec /\ WF_<<x, y>>(Next)
InvBad == x + y < 5
LivenessBad == <>(x = 9)
====
"#;
    let spec_path = write(dir.path(), "Kinds.tla", spec);
    let cases = [
        (
            "inv.cfg",
            "SPECIFICATION Spec\nINVARIANT InvBad\n",
            false,
            Actual::Violates {
                kind: "invariant".into(),
                name: "InvBad".into(),
            },
        ),
        (
            "live.cfg",
            "SPECIFICATION FairSpec\nPROPERTY LivenessBad\n",
            false,
            Actual::Violates {
                kind: "property".into(),
                name: "LivenessBad".into(),
            },
        ),
        (
            "dead.cfg",
            "SPECIFICATION Spec\n",
            true,
            Actual::Violates {
                kind: "deadlock".into(),
                name: "Deadlock".into(),
            },
        ),
    ];
    for (cfg_name, cfg_body, check_deadlock, expected) in cases {
        let cfg_path = write(dir.path(), cfg_name, cfg_body);
        let one = run_model(
            &spec_path,
            &cfg_path,
            Limits {
                check_deadlock,
                workers: 1,
                ..Limits::default()
            },
        );
        assert_eq!(one.actual, expected, "{cfg_name}");
        let four = run_model(
            &spec_path,
            &cfg_path,
            Limits {
                check_deadlock,
                workers: 4,
                ..Limits::default()
            },
        );
        assert_eq!(
            (four.actual, four.distinct, four.generated, four.depth),
            (one.actual, one.distinct, one.generated, one.depth),
            "{cfg_name}: workers=4 must match workers=1"
        );
    }
}

#[test]
fn multi_rule_mutant_batches_both_rules_partial_survival_and_control_data() {
    let dir = tempfile::tempdir().unwrap();
    // 1) Mutant breaks BOTH rules at different depths; both must pass as Ok with exact trace_len > 0.
    let both_break = r#"
import { flow, mutant, never, one, POST, refused } from 'anabasis'
const s = one('S', { a: 0, b: 0 })
const bug = mutant('drops guard', 'a too high', 'b too high')
flow('step', { times: 4 }, async () => {
  await POST('/step')
  if (s.a >= 1 && !bug) return refused()
  s.a += 1
  if (s.a >= 3) s.b += 1
})
never('a too high', () => s.a > 1)
never('b too high', () => s.b > 1)
"#;
    let p_both = write(dir.path(), "both.ts", both_break);
    for workers in [1, 2] {
        let out = run_single(
            &p_both,
            None,
            &CheckOptions {
                workers: Some(workers),
                ..options()
            },
        )
        .unwrap();
        assert_eq!(out.exit_code(), 0, "workers={workers}");
        assert_eq!(out.checks.len(), 3);
        assert_eq!(out.checks[1].status, ItemStatus::Ok);
        assert_eq!(out.checks[2].status, ItemStatus::Ok);
        assert!(out.checks[1].trace_len > 0 && out.checks[2].trace_len > 0);
        assert!(
            out.checks[1].depth < out.checks[2].depth,
            "rule a breaks earlier than rule b: {} vs {}",
            out.checks[1].depth,
            out.checks[2].depth
        );
    }

    // 2) Mutant breaks only the first rule and NOT the second -> first Ok, second Unexpected!
    let one_breaks = both_break.replace(
        "never('b too high', () => s.b > 1)",
        "never('b too high', () => s.b > 99)",
    );
    let p_one = write(dir.path(), "one.ts", &one_breaks);
    for workers in [1, 2] {
        let out = run_single(
            &p_one,
            None,
            &CheckOptions {
                workers: Some(workers),
                ..options()
            },
        )
        .unwrap();
        assert_eq!(out.exit_code(), 1, "workers={workers}");
        assert_eq!(out.checks[1].status, ItemStatus::Ok);
        assert_eq!(out.checks[2].status, ItemStatus::Unexpected);
        assert_eq!(out.checks[2].actual.verdict, "pass");
    }

    // 3) Multi-rule mutant with control data where control passes AND where control breaks one rule.
    let with_data_ok = r#"
import { flow, mutant, never, one, POST, refused, swap } from 'anabasis'
const cap = 1
const s = one('S', { a: 0, b: 0 })
const hasRoom = () => s.a < cap
mutant('drops guard', 'a too high', 'b too high', swap(hasRoom, () => true), swap(cap, 2))
flow('step', { times: 4 }, async () => {
  await POST('/step')
  if (!hasRoom()) return refused()
  s.a += 1
  if (s.a >= 3) s.b += 1
})
never('a too high', () => s.a > cap)
never('b too high', () => s.b > 0)
"#;
    let p_data_ok = write(dir.path(), "data_ok.ts", with_data_ok);
    let out = run_single(
        &p_data_ok,
        None,
        &CheckOptions {
            workers: Some(2),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(out.exit_code(), 0, "{:?}", out.checks);
    assert_eq!(out.checks[1].status, ItemStatus::Ok);
    assert_eq!(out.checks[2].status, ItemStatus::Ok);

    // Control data breaks rule 1 without the defect, while rule 2 still holds on control data:
    let with_data_bad = with_data_ok.replace(
        "never('a too high', () => s.a > cap)",
        "never('a too high', () => s.a > 1)",
    );
    let p_data_bad = write(dir.path(), "data_bad.ts", &with_data_bad);
    let out = run_single(
        &p_data_bad,
        None,
        &CheckOptions {
            workers: Some(2),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(out.exit_code(), 1, "{:?}", out.checks);
    assert_eq!(out.checks[1].status, ItemStatus::Unexpected);
    assert!(
        out.checks[1].message.contains("proves nothing"),
        "{}",
        out.checks[1].message
    );
    assert_eq!(out.checks[2].status, ItemStatus::Ok);
}

/// Randomized synthetic flow models (recorded seed `0x5EED_1044_CAFE_BABE`) verifying that
/// multi-rule mutant batching matches individual-rule runs on status, verdict, distinct_states,
/// trace_len, and idle-guard warnings across 1 and 2 workers.
#[test]
fn random_seeded_flows_match_single_rule_verdicts() {
    let dir = tempfile::tempdir().unwrap();
    let mut state: u64 = 0x5EED_1044_CAFE_BABE;
    let mut next = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state >> 33
    };

    for seed_idx in 0..8 {
        let cap_a = 1 + (next() % 3) as i64;
        let cap_b = 1 + (next() % 3) as i64;
        let times = (cap_a + cap_b + 1).min(5);
        let idle_thresh = if next() % 2 == 0 { 99 } else { cap_a };
        let b_limit = if next() % 3 == 0 { 99 } else { cap_b };
        let src = format!(
            r#"
import {{ flow, mutant, never, one, POST, refused }} from 'anabasis'
const s = one('S', {{ a: 0, b: 0 }})
const bug = mutant('skip guard', 'rule a', 'rule b')
flow('step', {{ times: {times} }}, async () => {{
  await POST('/step')
  if (s.a > {idle_thresh}) return refused()
  if (s.a >= {cap_a} && !bug) return refused()
  s.a += 1
  if (s.a >= {cap_a}) s.b += 1
}})
never('rule a', () => s.a > {cap_a})
never('rule b', () => s.b > {b_limit})
"#
        );
        let path = write(dir.path(), &format!("rnd_{seed_idx}.ts"), &src);
        let w1 = run_single(
            &path,
            None,
            &CheckOptions {
                workers: Some(1),
                ..options()
            },
        )
        .unwrap();
        let w2 = run_single(
            &path,
            None,
            &CheckOptions {
                workers: Some(2),
                ..options()
            },
        )
        .unwrap();
        assert_eq!(w1.exit_code(), w2.exit_code(), "seed={seed_idx}");
        for (c1, c2) in w1.checks.iter().zip(&w2.checks) {
            assert_eq!(c1.status, c2.status, "seed={seed_idx} check={}", c1.name);
            assert_eq!(c1.actual, c2.actual, "seed={seed_idx} check={}", c1.name);
            assert_eq!(
                c1.trace_len, c2.trace_len,
                "seed={seed_idx} check={}",
                c1.name
            );
            let warn1: Vec<&str> = c1.flow.as_ref().map_or(vec![], |f| {
                f.warnings.iter().map(|w| w.text.as_str()).collect()
            });
            let warn2: Vec<&str> = c2.flow.as_ref().map_or(vec![], |f| {
                f.warnings.iter().map(|w| w.text.as_str()).collect()
            });
            assert_eq!(warn1, warn2, "seed={seed_idx} warnings");
        }
        // Cross-check against running every check independently from the generated manifest.
        let manifest_path = dir.path().join(format!(".dist/rnd_{seed_idx}/checks.yaml"));
        if manifest_path.is_file() {
            let solo = run_manifest(
                &manifest_path,
                &CheckOptions {
                    workers: Some(1),
                    ..options()
                },
            )
            .unwrap();
            assert_eq!(w1.checks.len(), solo.checks.len(), "seed={seed_idx}");
            for (batched, ind) in w1.checks.iter().zip(&solo.checks) {
                assert_eq!(
                    batched.status, ind.status,
                    "seed={seed_idx} {}",
                    batched.name
                );
                assert_eq!(
                    batched.actual, ind.actual,
                    "seed={seed_idx} {}",
                    batched.name
                );
                assert_eq!(
                    batched.distinct_states, ind.distinct_states,
                    "seed={seed_idx} {}",
                    batched.name
                );
                assert_eq!(
                    batched.trace_len, ind.trace_len,
                    "seed={seed_idx} {}",
                    batched.name
                );
            }
        }
    }
}

/// Regression tests for constant guards, multi-worker determinism (>512 states/level across
/// 1, 2, 4 workers and `--max-states` boundary), error isolation in multi-rule mutants,
/// control-error trace reporting, and tight-limit design checks with 10 idle guards.
#[test]
fn constant_guards_and_parallel_multi_rule_determinism() {
    let dir = tempfile::tempdir().unwrap();

    // 1) Constant FALSE guard (`if (!bug) return refused()` in a flow without `times`):
    //    must keep the design valid and treat the guard as active (no idle warning).
    let const_false = r#"
import { flow, mutant, never, one, POST, refused } from 'anabasis'
const box = one('Box', { n: 0 })
const bug = mutant('allows step', 'never happens')
flow('go', async () => {
  await POST('/go')
  if (!bug) return refused()
  box.n += 1
})
never('never happens', () => box.n > 0)
"#;
    let p_cf = write(dir.path(), "const_false.ts", const_false);
    for workers in [1, 2] {
        let out = run_single(
            &p_cf,
            None,
            &CheckOptions {
                workers: Some(workers),
                ..options()
            },
        )
        .unwrap();
        assert_eq!(
            out.exit_code(),
            0,
            "const_false workers={workers}: {:?}",
            out.checks
        );
        assert!(
            out.checks[0].flow.as_ref().unwrap().warnings.is_empty(),
            "const_false should have no idle warnings: {:?}",
            out.checks[0].flow
        );
    }

    // 2) Constant TRUE guard (`if (bug) return refused()` -> Unrefused_1 is constant TRUE, dropped
    //    by build_model!) followed by an active guard (`if (box.n >= 2) return refused()`):
    //    must warn ONLY on the constant TRUE guard line, NOT the active guard after it.
    let const_true = r#"
import { flow, mutant, never, one, POST, refused } from 'anabasis'
const box = one('Box', { n: 0 })
const bug = mutant('always refuses', 'too high')
flow('inc', { times: 3 }, async () => {
  await POST('/inc')
  if (bug) return refused()
  if (box.n >= 2 && !bug) return refused()
  box.n += 1
})
never('too high', () => box.n > 2)
"#;
    let p_ct = write(dir.path(), "const_true.ts", const_true);
    let out = run_single(
        &p_ct,
        None,
        &CheckOptions {
            workers: Some(2),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(out.checks[0].status, ItemStatus::Ok, "{:?}", out.checks[0]);
    let warnings = &out.checks[0].flow.as_ref().unwrap().warnings;
    assert_eq!(warnings.len(), 1, "warnings={warnings:?}");
    assert!(
        warnings[0].text.contains("if (bug) return refused()"),
        "expected warning on constant TRUE guard: {:?}",
        warnings[0]
    );

    // 3) Parallel multi-rule mutant (>512 states/level so par.rs workers actually run):
    //    exact distinct_states, generated_states, depth, trace_len, and --max-states verdicts
    //    must be identical across 1, 2, and 4 workers.
    let big_multi = r#"
import { commit, flow, many, mutant, never, one, oneOf, POST, provider, refused } from 'anabasis'
const items = many('Item', 3, { s: ['A', 'B', 'C', 'D'], v: 0 })
const tot = one('Tot', { x: 0, y: 0 })
const p = provider('p', () => oneOf('ok', 'no'))
const skip = mutant('skip', 'x high', 'y high')
flow('work', items, { times: 5 }, async (it) => {
  await POST('/w', { it })
  if (it.s !== 'A' && !skip) return refused()
  it.s = 'B'
  await commit()
  const a = await p()
  if (a === 'ok') {
    it.s = 'C'
    it.v += 1
    tot.x += 1
    if (tot.x >= 4) tot.y += 1
  } else {
    it.s = 'D'
  }
})
never('x high', () => tot.x > 3)
never('y high', () => tot.y > 1)
"#;
    let p_big = write(dir.path(), "big_multi.ts", big_multi);
    let r1 = run_single(
        &p_big,
        None,
        &CheckOptions {
            workers: Some(1),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(r1.exit_code(), 0, "{:?}", r1.checks);
    for workers in [2, 4] {
        let rw = run_single(
            &p_big,
            None,
            &CheckOptions {
                workers: Some(workers),
                ..options()
            },
        )
        .unwrap();
        assert_eq!(r1.exit_code(), rw.exit_code(), "workers={workers}");
        for (a, b) in r1.checks.iter().zip(&rw.checks) {
            assert_eq!(a.status, b.status, "workers={workers} {}", a.name);
            assert_eq!(a.actual, b.actual, "workers={workers} {}", a.name);
            assert_eq!(
                a.distinct_states, b.distinct_states,
                "workers={workers} {}",
                a.name
            );
            assert_eq!(
                a.generated_states, b.generated_states,
                "workers={workers} {}",
                a.name
            );
            assert_eq!(a.depth, b.depth, "workers={workers} {}", a.name);
            assert_eq!(a.trace_len, b.trace_len, "workers={workers} {}", a.name);
        }
    }
    // Check --max-states right below rule 2's hit count: must be Budget for BOTH 1 and 4 workers!
    let r2_states = r1.checks[2].distinct_states;
    assert!(
        r2_states > 10,
        "expected non-trivial state count, got {r2_states}"
    );
    for workers in [1, 4] {
        let bounded = run_single(
            &p_big,
            None,
            &CheckOptions {
                workers: Some(workers),
                max_states: Some(r2_states - 1),
                ..options()
            },
        )
        .unwrap();
        assert_eq!(
            bounded.checks[2].status,
            ItemStatus::Budget,
            "workers={workers} max_states={}",
            r2_states - 1
        );
    }

    // 4) Evaluation error on rule 2 must NOT poison rule 1's real violation verdict:
    let err_multi = r#"
import { flow, mutant, never, one, POST, refused } from 'anabasis'
const s = one('S', { a: 0, b: 1000000 })
const bug = mutant('skip', 'a high', 'b overflows')
flow('step', { times: 4 }, async () => {
  await POST('/s')
  if (s.a >= 1 && !bug) return refused()
  s.a += 1
})
never('a high', () => s.a > 2)
never('b overflows', () => s.b * s.b * s.b > 0)
"#;
    let p_err = write(dir.path(), "err_multi.ts", err_multi);
    let out = run_single(
        &p_err,
        None,
        &CheckOptions {
            workers: Some(2),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(
        out.checks[1].status,
        ItemStatus::Ok,
        "rule 1 should still violate cleanly: {:?}",
        out.checks[1]
    );
    assert_eq!(
        out.checks[2].status,
        ItemStatus::Unexpected,
        "rule 2 should report eval error: {:?}",
        out.checks[2]
    );
    assert_eq!(out.checks[2].actual.verdict, "error");

    // 5) Multi-rule mutant whose control fails with an evaluation error (on control data only):
    //    report must keep a concrete trace matching `trace_len > 0`.
    let ctrl_err = r#"
import { flow, mutant, never, one, POST, refused, swap } from 'anabasis'
const big = 1
const s = one('S', { a: 0, b: 0 })
const hasRoom = () => s.a < 1 && big * big * big > 0
mutant('drops guard', 'a high', 'b high', swap(hasRoom, () => true), swap(big, 10000000))
flow('step', { times: 4 }, async () => {
  await POST('/step')
  if (!hasRoom()) return refused()
  s.a += 1
  if (s.a >= 3) s.b += 1
})
never('a high', () => s.a > 1)
never('b high', () => s.b > 0)
"#;
    let p_ce = write(dir.path(), "ctrl_err.ts", ctrl_err);
    let out = run_single(
        &p_ce,
        None,
        &CheckOptions {
            workers: Some(2),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(out.checks[0].status, ItemStatus::Ok, "{:?}", out.checks[0]);
    for k in [1, 2] {
        let item = &out.checks[k];
        assert_eq!(item.status, ItemStatus::Unexpected, "{item:?}");
        assert!(item.trace_len > 0, "expected trace_len > 0: {item:?}");
        let trace = item
            .trace
            .as_ref()
            .expect("mutant trace must be materialized when control fails without a trace");
        assert_eq!(trace.len(), item.trace_len, "{item:?}");
    }

    // 6) Tight-limit regression: a design with 10 all-idle guards stays on the exact design-only
    //    BFS path (`guards::idle` runs after, never inflating the design's time/memory/state budget).
    let ten_idle = r#"
import { flow, never, one, POST, refused } from 'anabasis'
const s = one('S', { a: 0, b: 0 })
flow('step', { times: 5 }, async () => {
  await POST('/step')
  if (s.a > 100) return refused()
  if (s.a > 101) return refused()
  if (s.a > 102) return refused()
  if (s.a > 103) return refused()
  if (s.a > 104) return refused()
  if (s.a > 105) return refused()
  if (s.a > 106) return refused()
  if (s.a > 107) return refused()
  if (s.a > 108) return refused()
  if (s.a > 109) return refused()
  s.a += 1
  if (s.a >= 3) s.b += 1
})
never('impossible', () => s.a > 50)
"#;
    let p_idle = write(dir.path(), "ten_idle.ts", ten_idle);
    let baseline = run_single(&p_idle, None, &options()).unwrap();
    assert_eq!(baseline.checks[0].status, ItemStatus::Ok);
    let exact_states = baseline.checks[0].distinct_states;
    let safe_mem_mb = (everystate::memlimit::used().unwrap_or(0) >> 20)
        .saturating_add(256)
        .max(256);
    let tight = run_single(
        &p_idle,
        None,
        &CheckOptions {
            workers: Some(2),
            max_states: Some(exact_states),
            max_memory_mb: Some(safe_mem_mb),
            timeout_s: Some(5),
            ..options()
        },
    )
    .unwrap();
    assert_eq!(
        tight.checks[0].status,
        ItemStatus::Ok,
        "{:?}",
        tight.checks[0]
    );
    assert_eq!(
        tight.checks[0].flow.as_ref().unwrap().warnings.len(),
        10,
        "all 10 idle guards still reported"
    );
}

/// Interaction between `Watch::multi_rule` and `#326` cancellation (absolute memory ceiling and
/// timeout): when rule 1 violates early and the shared search hits memory or timeout before rule 2
/// violates, rule 1 must report `violates` (Ok) and rule 2 must report `budget` (never `pass`),
/// for both 1 and 4 workers.
#[test]
fn multi_rule_early_violation_then_memory_or_timeout_budget_never_reports_pass() {
    let dir = tempfile::tempdir().unwrap();
    // Design passes in 1 state (`!bug` refuses every action). In the mutant, rule 1 (`early`)
    // violates at depth 2 while rule 2 (`never_hit`) never violates across an unbounded state space.
    let flow = r#"
import { flow, limits, many, mutant, never, one, POST, refused } from 'anabasis'
limits({ states: 50_000_000, memoryMb: 4096 })
const items = many('Item', 6, { n: 0, a: 0, b: 0 })
const s = one('S', { early: 0 })
const bug = mutant('unbounded growth', 'early', 'never_hit')
flow('grow', items, async (it) => {
  await POST('/grow', { it })
  if (!bug) return refused()
  it.n += 1
  it.a += 1
  it.b += 1
  if (it.n >= 2) s.early += 1
})
never('early', () => s.early > 0)
never('never_hit', () => s.early < 0)
"#;
    let path = write(dir.path(), "cross_budget.ts", flow);

    // 1) Timeout ceiling: rule 1 violates early, rule 2 hits Budget(Timeout), never Pass.
    for workers in [1, 4] {
        let out = run_single(
            &path,
            None,
            &CheckOptions {
                workers: Some(workers),
                timeout_s: Some(1),
                max_states: Some(50_000_000),
                ..options()
            },
        )
        .unwrap();
        assert_eq!(
            out.checks[0].status,
            ItemStatus::Ok,
            "timeout workers={workers} design: {:?}",
            out.checks[0]
        );
        assert_eq!(
            out.checks[1].status,
            ItemStatus::Ok,
            "timeout workers={workers} rule 1: {:?}",
            out.checks[1]
        );
        assert_eq!(out.checks[1].actual.verdict, "violates");
        assert_eq!(
            out.checks[2].status,
            ItemStatus::Budget,
            "timeout workers={workers} rule 2 must be Budget, never Pass: {:?}",
            out.checks[2]
        );
        assert_eq!(out.checks[2].actual.verdict, "budget");
        assert_eq!(out.checks[2].actual.budget, Some("timeout"));
    }

    // 2) Absolute memory ceiling: set just above current process RSS so the design (1 state)
    //    passes, rule 1 violates early, and unbounded growth trips MaxMemory before rule 2.
    if everystate::memlimit::used().is_some() {
        for workers in [1, 4] {
            everystate::memlimit::reclaim();
            let base_mb = everystate::memlimit::used().unwrap() >> 20;
            let ceiling_mb = base_mb.saturating_add(24).max(32);
            let out = run_single(
                &path,
                None,
                &CheckOptions {
                    workers: Some(workers),
                    max_memory_mb: Some(ceiling_mb),
                    max_states: Some(50_000_000),
                    timeout_s: Some(30),
                    ..options()
                },
            )
            .unwrap();
            assert_eq!(
                out.checks[0].status,
                ItemStatus::Ok,
                "memory workers={workers} ceiling={ceiling_mb}MB design: {:?}",
                out.checks[0]
            );
            assert_eq!(
                out.checks[1].status,
                ItemStatus::Ok,
                "memory workers={workers} ceiling={ceiling_mb}MB rule 1: {:?}",
                out.checks[1]
            );
            assert_eq!(out.checks[1].actual.verdict, "violates");
            assert_eq!(
                out.checks[2].status,
                ItemStatus::Budget,
                "memory workers={workers} ceiling={ceiling_mb}MB rule 2 must be Budget, never Pass: {:?}",
                out.checks[2]
            );
            assert_eq!(out.checks[2].actual.verdict, "budget");
            assert_eq!(out.checks[2].actual.budget, Some("max_memory"));
        }
    }
}
