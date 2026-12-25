use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;

use crate::cause::Cause;
use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::config::ProjectConfig;
use crate::formal::{self, FormalReport, FormalStatus};
use crate::lifecycle::Workbench;
use crate::runner::Outcome;
use crate::spec::ReproductionSpec;

use super::*;

fn level1_config() -> ProjectConfig {
    ProjectConfig::parse_str(
        r#"version: 2
services:
  api:
    url: http://127.0.0.1:3000
"#,
    )
    .unwrap()
}

fn level2_config(default_slots: u8, max_slots: u8) -> ProjectConfig {
    ProjectConfig::parse_str(&format!(
        r#"version: 2
services:
  api:
    port: 18080
slots:
  default: {default_slots}
  max: {max_slots}
lifecycle:
  up: "true"
  down: "true"
"#
    ))
    .unwrap()
}

fn make_spec_yaml(id: &str, forged_ip: bool) -> String {
    let header_block = if forged_ip {
        "    headers:\n      x-forwarded-for: \"192.0.2.1\"\n"
    } else {
        ""
    };
    format!(
        r#"id: {id}
title: Spec {id}
source: test
requires:
  forge_origin_ip: {forged_ip}
steps:
  - type: http
    name: check status
    service: api
    method: GET
    path: /health
{header_block}    expect:
      status: 200
"#
    )
}

fn loaded_specs(ids: &[&str]) -> Vec<LoadedSpec> {
    ids.iter()
        .map(|id| {
            let spec = ReproductionSpec::parse_str(&make_spec_yaml(id, false)).unwrap();
            LoadedSpec {
                id: (*id).to_string(),
                file: PathBuf::from(format!("{id}.yaml")),
                spec,
            }
        })
        .collect()
}

fn attempt(outcome: Outcome, summary: &str) -> Attempt {
    Attempt {
        outcome,
        summary: summary.to_string(),
        evidence_dir: Some(PathBuf::from(format!("/ev/{summary}"))),
        steps_file: Some(PathBuf::from(format!("/ev/{summary}/steps.jsonl"))),
        replay_html: None,
        formal: None,
        formal_report: None,
        cause: match outcome {
            Outcome::Pass => None,
            Outcome::Fail => Some(Cause::Product),
            Outcome::Inconclusive => Some(Cause::Environment),
        },
        phases: Default::default(),
        warning: None,
        reused_environment: false,
    }
}

fn attempt_with(outcome: Outcome, cause: Option<Cause>, reused: bool, summary: &str) -> Attempt {
    Attempt {
        cause,
        reused_environment: reused,
        ..attempt(outcome, summary)
    }
}

#[test]
fn a_product_failure_that_shows_once_never_turns_green_on_the_second_try() {
    // Fail then Pass is Flaky, with or without a reused environment.
    let (status, summary, cited, retried, warning) = classify_attempts(&[
        attempt(Outcome::Fail, "coin came up 500"),
        attempt(Outcome::Pass, "ok"),
    ]);
    assert_eq!(
        (status, cited, retried),
        (SuiteStatus::Flaky, Some(0), false)
    );
    assert!(warning.is_none());
    assert!(summary.contains("coin came up 500"), "{summary}");
    assert!(
        !summary.contains("reused environment"),
        "a cold first attempt has nothing to say about reuse: {summary}"
    );

    // Inconclusive that blames the product (a request took the service down, setup got a
    // 5xx) is a product bug that showed once: Flaky, not Pass.
    let (status, summary, cited, retried, _) = classify_attempts(&[
        attempt_with(
            Outcome::Inconclusive,
            Some(Cause::Product),
            false,
            "service went down",
        ),
        attempt(Outcome::Pass, "ok"),
    ]);
    assert_eq!(
        (status, cited, retried),
        (SuiteStatus::Flaky, Some(0), false)
    );
    assert!(summary.contains("service went down"), "{summary}");
    assert!(summary.contains("product misbehaved"), "{summary}");

    // Environment, spec, and limit causes keep today's Pass with a warning.
    for cause in [Cause::Environment, Cause::Spec, Cause::Limit] {
        let (status, _, cited, retried, warning) = classify_attempts(&[
            attempt_with(Outcome::Inconclusive, Some(cause), false, "hiccup"),
            attempt(Outcome::Pass, "ok"),
        ]);
        assert_eq!(
            (status, cited, retried),
            (SuiteStatus::Pass, Some(1), true),
            "{cause:?}"
        );
        assert!(warning.unwrap().contains("hiccup"));
    }
}

#[test]
fn a_failure_in_a_reused_environment_that_passes_in_a_fresh_one_names_both_explanations() {
    for first in [
        attempt_with(Outcome::Fail, Some(Cause::Product), true, "wrong status"),
        attempt_with(
            Outcome::Inconclusive,
            Some(Cause::Product),
            true,
            "wrong status",
        ),
    ] {
        let (status, summary, cited, retried, _) =
            classify_attempts(&[first, attempt(Outcome::Pass, "ok")]);
        assert_eq!(
            (status, cited, retried),
            (SuiteStatus::Flaky, Some(0), false)
        );
        assert!(summary.contains("reused environment"), "{summary}");
        assert!(summary.contains("intermittent"), "{summary}");
        assert!(summary.contains("another spec"), "{summary}");
        assert!(
            summary.contains("requires.fresh_environment: true"),
            "{summary}"
        );
        assert!(summary.contains("wrong status"), "{summary}");
    }
}

#[test]
fn the_repeat_of_a_failure_is_flagged_so_a_reusing_suite_starts_it_clean() {
    let specs = loaded_specs(&["x"]);
    let seen = Mutex::new(Vec::new());
    let items = execute_queue_ordered(
        &specs,
        None,
        1,
        None,
        || (),
        |_, _, repeat| {
            seen.lock().unwrap().push(repeat);
            if repeat {
                attempt(Outcome::Pass, "ok")
            } else {
                attempt_with(Outcome::Fail, Some(Cause::Product), true, "boom")
            }
        },
    );
    assert_eq!(*seen.lock().unwrap(), [false, true], "no third execution");
    assert_eq!(items[0].status, SuiteStatus::Flaky);
    assert_eq!(items[0].attempts, 2);
    assert_eq!(items[0].cause, Some(Cause::Product));
    assert_eq!(
        items[0].evidence,
        Some(PathBuf::from("/ev/boom/steps.jsonl")),
        "the failing, reused attempt is the one cited"
    );
}

fn run_scripted(
    ids: &[&str],
    script: &[(&str, &[Outcome])],
    parallel: usize,
    budget: Option<Duration>,
) -> SuiteOutput {
    let specs = loaded_specs(ids);
    let counts: BTreeMap<String, AtomicUsize> = ids
        .iter()
        .map(|id| ((*id).to_string(), AtomicUsize::new(0)))
        .collect();
    let items = execute_queue(&specs, parallel, budget, |loaded| {
        let n = counts[&loaded.id].fetch_add(1, Ordering::SeqCst);
        let outcomes = script
            .iter()
            .find(|(id, _)| *id == loaded.id)
            .map(|(_, o)| *o)
            .unwrap();
        attempt(outcomes[n], &format!("{}-{}", loaded.id, n + 1))
    });
    build_suite_output(
        Some("0123456789abcdef0123456789abcdef01234567".into()),
        PathBuf::from("specs"),
        PathBuf::from("out"),
        parallel as u8,
        None,
        Duration::from_millis(1500),
        Vec::new(),
        items,
        Vec::new(),
        Vec::new(),
    )
}

#[test]
fn retry_matrix_covers_all_combinations_and_exit_codes() {
    // 1. All Pass -> 1 attempt each, exit 0
    let all_pass = run_scripted(
        &["a", "b"],
        &[("a", &[Outcome::Pass]), ("b", &[Outcome::Pass])],
        2,
        None,
    );
    assert_eq!(
        (all_pass.total, all_pass.passed, all_pass.exit_code()),
        (2, 2, EXIT_OK)
    );
    assert!(all_pass.items.iter().all(|i| i.attempts == 1));

    // 2. Fail+Fail -> Fail, Fail+Pass -> Flaky (cites first failing attempt), exit 1
    let fail_and_flaky = run_scripted(
        &["f", "fl"],
        &[
            ("f", &[Outcome::Fail, Outcome::Fail]),
            ("fl", &[Outcome::Fail, Outcome::Pass]),
        ],
        1,
        None,
    );
    assert_eq!(fail_and_flaky.items[0].status, SuiteStatus::Fail);
    assert_eq!(fail_and_flaky.items[0].attempts, 2);
    assert_eq!(
        fail_and_flaky.items[0].evidence,
        Some(PathBuf::from("/ev/f-2/steps.jsonl"))
    );
    assert_eq!(fail_and_flaky.items[1].status, SuiteStatus::Flaky);
    assert_eq!(fail_and_flaky.items[1].attempts, 2);
    assert_eq!(
        fail_and_flaky.items[1].evidence,
        Some(PathBuf::from("/ev/fl-1/steps.jsonl"))
    );
    assert_eq!(
        (
            fail_and_flaky.failed,
            fail_and_flaky.flaky,
            fail_and_flaky.exit_code()
        ),
        (1, 1, EXIT_FAIL)
    );

    // 3. Inconclusive+Pass -> Pass with retried_after_inconclusive warning, exit 0 alone
    let retried = run_scripted(
        &["r"],
        &[("r", &[Outcome::Inconclusive, Outcome::Pass])],
        1,
        None,
    );
    assert_eq!(retried.items[0].status, SuiteStatus::Pass);
    assert!(retried.items[0].retried_after_inconclusive);
    assert!(
        retried.items[0]
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("retried_after_inconclusive"))
    );
    assert_eq!(retried.exit_code(), EXIT_OK);
    let md = retried.render_markdown();
    assert!(md.contains("retried after inconclusive"), "{md}");
    assert!(md.contains("Pass (retried after inconclusive)"), "{md}");

    // 4. Fail+Inconclusive, Inconclusive+Fail, Inconclusive+Inconclusive -> Inconclusive, exit 2
    let inc = run_scripted(
        &["fi", "if", "ii"],
        &[
            ("fi", &[Outcome::Fail, Outcome::Inconclusive]),
            ("if", &[Outcome::Inconclusive, Outcome::Fail]),
            ("ii", &[Outcome::Inconclusive, Outcome::Inconclusive]),
        ],
        1,
        None,
    );
    for item in &inc.items {
        assert_eq!(item.status, SuiteStatus::Inconclusive, "{}", item.id);
    }
    assert_eq!(
        inc.items[0].evidence,
        Some(PathBuf::from("/ev/fi-1/steps.jsonl"))
    );
    assert_eq!(
        inc.items[1].evidence,
        Some(PathBuf::from("/ev/if-2/steps.jsonl"))
    );
    assert_eq!(
        inc.items[2].evidence,
        Some(PathBuf::from("/ev/ii-2/steps.jsonl"))
    );
    assert_eq!(inc.exit_code(), EXIT_INCONCLUSIVE);

    // 5. Fail/Flaky wins over Inconclusive/NotRun -> exit 1
    let mixed = run_scripted(
        &["fl", "ii"],
        &[
            ("fl", &[Outcome::Fail, Outcome::Pass]),
            ("ii", &[Outcome::Inconclusive, Outcome::Inconclusive]),
        ],
        1,
        None,
    );
    assert_eq!(mixed.exit_code(), EXIT_FAIL);

    // 6. Empty output -> exit 2
    let empty = build_suite_output(
        None,
        PathBuf::from("specs"),
        PathBuf::from("out"),
        1,
        None,
        Duration::ZERO,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(empty.exit_code(), EXIT_INCONCLUSIVE);
}

#[test]
fn budget_marks_unstarted_specs_not_run_with_exit_2() {
    let ran = AtomicUsize::new(0);
    let specs = loaded_specs(&["a", "b", "c"]);
    let items = execute_queue(&specs, 1, Some(Duration::ZERO), |_| {
        ran.fetch_add(1, Ordering::SeqCst);
        attempt(Outcome::Pass, "ok")
    });
    let out = build_suite_output(
        None,
        PathBuf::from("specs"),
        PathBuf::from("out"),
        1,
        Some(0),
        Duration::ZERO,
        Vec::new(),
        items,
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert_eq!(
        (out.not_run, out.passed, out.exit_code()),
        (3, 0, EXIT_INCONCLUSIVE)
    );

    // Budget expiring mid-suite runs first spec and leaves the rest NotRun.
    let items_mid = execute_queue(&specs, 1, Some(Duration::from_millis(30)), |_| {
        std::thread::sleep(Duration::from_millis(45));
        attempt(Outcome::Pass, "ok")
    });
    assert_eq!(items_mid[0].status, SuiteStatus::Pass);
    assert_eq!(items_mid[1].status, SuiteStatus::NotRun);
    assert_eq!(items_mid[2].status, SuiteStatus::NotRun);
}

#[test]
fn parallel_execution_preserves_directory_order() {
    let ids = ["a", "b", "c", "d", "e", "f"];
    let specs = loaded_specs(&ids);
    let items = execute_queue(&specs, 6, None, |loaded| {
        let pos = ids.iter().position(|id| *id == loaded.id).unwrap() as u64;
        std::thread::sleep(Duration::from_millis(15 * (6 - pos)));
        attempt(Outcome::Pass, &loaded.id)
    });
    let returned: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(returned, ids);
}

#[test]
fn pre_validation_refuses_empty_yml_duplicate_id_invalid_spec_and_symlinks() {
    let cfg = level1_config();

    // Missing directory
    let missing = tempfile::tempdir().unwrap();
    let err = discover_and_validate_specs(&missing.path().join("nope"), &cfg).unwrap_err();
    assert!(err.to_string().contains("not accessible"), "{err:#}");

    // Empty directory
    let empty = tempfile::tempdir().unwrap();
    let err = discover_and_validate_specs(empty.path(), &cfg).unwrap_err();
    assert!(err.to_string().contains("no reproduction specs"), "{err:#}");

    // `.yml` file refused
    let yml_dir = tempfile::tempdir().unwrap();
    std::fs::write(yml_dir.path().join("a.yaml"), make_spec_yaml("a", false)).unwrap();
    std::fs::write(yml_dir.path().join("b.yml"), make_spec_yaml("b", false)).unwrap();
    let err = discover_and_validate_specs(yml_dir.path(), &cfg).unwrap_err();
    assert!(
        err.to_string().contains("extension must be .yaml"),
        "{err:#}"
    );

    // Duplicate `id` refused
    let dup_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dup_dir.path().join("01.yaml"),
        make_spec_yaml("same-id", false),
    )
    .unwrap();
    std::fs::write(
        dup_dir.path().join("02.yaml"),
        make_spec_yaml("same-id", false),
    )
    .unwrap();
    let err = discover_and_validate_specs(dup_dir.path(), &cfg).unwrap_err();
    assert!(
        err.to_string().contains("duplicate spec id 'same-id'"),
        "{err:#}"
    );

    // Spec referencing unknown service refused against ProjectConfig
    let bad_svc_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        bad_svc_dir.path().join("bad.yaml"),
        r#"id: bad-svc
title: Unknown service
source: test
steps:
  - type: http
    name: call unknown
    service: ghost-api
    method: GET
    path: /
    expect:
      status: 200
"#,
    )
    .unwrap();
    let err = discover_and_validate_specs(bad_svc_dir.path(), &cfg).unwrap_err();
    assert!(err.to_string().contains("ghost-api"), "{err:#}");

    // Subdirectory with yaml is skipped (not an error) and reported
    let sub_dir = tempfile::tempdir().unwrap();
    std::fs::write(sub_dir.path().join("ok.yaml"), make_spec_yaml("ok", false)).unwrap();
    std::fs::create_dir_all(sub_dir.path().join("nested")).unwrap();
    std::fs::write(
        sub_dir.path().join("nested/sub.yaml"),
        make_spec_yaml("sub", false),
    )
    .unwrap();
    let (loaded, skipped) = discover_and_validate_specs(sub_dir.path(), &cfg).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0].ends_with("nested"));
}

#[cfg(unix)]
#[test]
fn pre_validation_refuses_broken_and_escaping_symlinks() {
    use std::os::unix::fs::symlink;
    let cfg = level1_config();

    // Broken symlink
    let dir1 = tempfile::tempdir().unwrap();
    std::fs::write(dir1.path().join("ok.yaml"), make_spec_yaml("ok", false)).unwrap();
    symlink(
        dir1.path().join("does-not-exist.yaml"),
        dir1.path().join("broken.yaml"),
    )
    .unwrap();
    let err = discover_and_validate_specs(dir1.path(), &cfg).unwrap_err();
    assert!(err.to_string().contains("broken symlink"), "{err:#}");

    // Symlink escaping suite directory
    let outside = tempfile::tempdir().unwrap();
    let ext_file = outside.path().join("ext.yaml");
    std::fs::write(&ext_file, make_spec_yaml("ext", false)).unwrap();

    let dir2 = tempfile::tempdir().unwrap();
    std::fs::write(dir2.path().join("ok.yaml"), make_spec_yaml("ok", false)).unwrap();
    symlink(&ext_file, dir2.path().join("escape.yaml")).unwrap();
    let err = discover_and_validate_specs(dir2.path(), &cfg).unwrap_err();
    assert!(
        err.to_string().contains("points outside suite directory"),
        "{err:#}"
    );
}

#[test]
fn validates_parallel_against_level1_and_slots() {
    let dir = tempfile::tempdir().unwrap();

    let wb_l1 = Workbench::from_config(
        level1_config(),
        dir.path().to_path_buf(),
        None,
        None,
        Some(4),
    )
    .unwrap();
    assert!(
        validate_suite_params(
            &wb_l1,
            &SuiteOptions {
                parallel: 0,
                ..Default::default()
            }
        )
        .is_err()
    );
    let err_l1 = validate_suite_params(
        &wb_l1,
        &SuiteOptions {
            parallel: 2,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err_l1.to_string().contains("Level 2"), "{err_l1:#}");
    assert!(
        validate_suite_params(
            &wb_l1,
            &SuiteOptions {
                parallel: 1,
                ..Default::default()
            }
        )
        .is_ok()
    );

    let wb_l2 = Workbench::from_config(
        level2_config(2, 4),
        dir.path().to_path_buf(),
        None,
        None,
        None,
    )
    .unwrap();
    let err_slots = validate_suite_params(
        &wb_l2,
        &SuiteOptions {
            parallel: 3,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err_slots
            .to_string()
            .contains("cannot exceed available slots"),
        "{err_slots:#}"
    );
    assert!(
        validate_suite_params(
            &wb_l2,
            &SuiteOptions {
                parallel: 2,
                ..Default::default()
            }
        )
        .is_ok()
    );
}

#[test]
fn collect_failed_replays_copies_non_passing_and_skips_pass_and_partial() {
    let work = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();

    let make_ev = |id: &str, with_md: bool| {
        let ev = work.path().join(id);
        std::fs::create_dir_all(&ev).unwrap();
        std::fs::write(ev.join("replay.html"), format!("html-{id}")).unwrap();
        if with_md {
            std::fs::write(ev.join("replay.md"), format!("md-{id}")).unwrap();
        }
        let steps = ev.join("steps.jsonl");
        let lines = [
            json!({"step": 1, "type": "http", "name": "setup", "role": "setup", "verdict": "match", "detail": "ok"}),
            json!({"step": 2, "type": "http", "name": "assert 404", "role": "proof", "verdict": "mismatch", "detail": "expected 404, got 200"}),
        ];
        std::fs::write(
            &steps,
            lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();
        (ev.clone(), steps, ev.join("replay.html"))
    };

    let (ev_pass, steps_pass, html_pass) = make_ev("ok", true);
    let (ev_fail, steps_fail, html_fail) = make_ev("fail", true);
    let (ev_nomd, steps_nomd, html_nomd) = make_ev("no-md", false);

    let mut items = vec![
        SuiteItem {
            id: "ok".into(),
            title: "ok".into(),
            tags: Vec::new(),
            file: PathBuf::from("ok.yaml"),
            status: SuiteStatus::Pass,
            summary: "ok".into(),
            evidence: Some(steps_pass),
            replay: None,
            failed_step: None,
            forged_ip: false,
            retried_after_inconclusive: false,
            warning: None,
            formal: None,
            cause: None,
            phases: Default::default(),
            attempts: 1,
            duration_ms: 10,
            attempt_evidence_dir: Some(ev_pass),
            attempt_replay_html: Some(html_pass),
            attempt_formal_report: None,
        },
        SuiteItem {
            id: "fail".into(),
            title: "fail".into(),
            tags: Vec::new(),
            file: PathBuf::from("fail.yaml"),
            status: SuiteStatus::Fail,
            summary: "expected 404".into(),
            evidence: Some(steps_fail),
            replay: None,
            failed_step: None,
            forged_ip: false,
            retried_after_inconclusive: false,
            warning: None,
            formal: None,
            cause: None,
            phases: Default::default(),
            attempts: 2,
            duration_ms: 20,
            attempt_evidence_dir: Some(ev_fail),
            attempt_replay_html: Some(html_fail),
            attempt_formal_report: None,
        },
        SuiteItem {
            id: "no-md".into(),
            title: "no-md".into(),
            tags: Vec::new(),
            file: PathBuf::from("no-md.yaml"),
            status: SuiteStatus::Fail,
            summary: "missing md".into(),
            evidence: Some(steps_nomd),
            replay: None,
            failed_step: None,
            forged_ip: false,
            retried_after_inconclusive: false,
            warning: None,
            formal: None,
            cause: None,
            phases: Default::default(),
            attempts: 2,
            duration_ms: 20,
            attempt_evidence_dir: Some(ev_nomd),
            attempt_replay_html: Some(html_nomd),
            attempt_formal_report: None,
        },
    ];

    collect_failed_replays(out.path(), &mut items);

    // Pass never copies replay or sets failed_step
    assert_eq!(items[0].replay, None);
    assert_eq!(items[0].failed_step, None);
    assert!(!out.path().join("replays/ok.html").exists());

    // Fail copies both html & md and populates failed_step
    assert_eq!(items[1].replay.as_deref(), Some("replays/fail.html"));
    assert_eq!(
        std::fs::read_to_string(out.path().join("replays/fail.html")).unwrap(),
        "html-fail"
    );
    assert_eq!(
        std::fs::read_to_string(out.path().join("replays/fail.md")).unwrap(),
        "md-fail"
    );
    let fs = items[1].failed_step.as_ref().unwrap();
    assert_eq!(fs.source, "step");
    assert_eq!(fs.index, Some(2));
    assert_eq!(fs.name, "assert 404");
    assert_eq!(fs.reason, "expected 404, got 200");

    // Partial copy (missing replay.md) cleans up html and leaves replay = None
    assert_eq!(items[2].replay, None);
    assert!(!out.path().join("replays/no-md.html").exists());
}

#[cfg(unix)]
#[test]
fn collect_failed_replays_refuses_symlinks_escaping_evidence() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let secret_file = outside.path().join("secret.txt");
    std::fs::write(&secret_file, "TOP_SECRET_DATA").unwrap();

    let ev = tempfile::tempdir().unwrap();
    symlink(&secret_file, ev.path().join("replay.html")).unwrap();
    std::fs::write(ev.path().join("replay.md"), "md").unwrap();

    let out = tempfile::tempdir().unwrap();
    let mut items = vec![SuiteItem {
        id: "sym".into(),
        title: "sym".into(),
        tags: Vec::new(),
        file: PathBuf::from("sym.yaml"),
        status: SuiteStatus::Fail,
        summary: "boom".into(),
        evidence: None,
        replay: None,
        failed_step: None,
        forged_ip: false,
        retried_after_inconclusive: false,
        warning: None,
        formal: None,
        cause: None,
        phases: Default::default(),
        attempts: 2,
        duration_ms: 10,
        attempt_evidence_dir: Some(ev.path().to_path_buf()),
        attempt_replay_html: Some(ev.path().join("replay.html")),
        attempt_formal_report: None,
    }];

    collect_failed_replays(out.path(), &mut items);
    assert_eq!(items[0].replay, None);
    assert!(!out.path().join("replays/sym.html").exists());
    assert!(!out.path().join("replays/sym.md").exists());

    // Also test symlink on replay.md while replay.html is regular
    let ev2 = tempfile::tempdir().unwrap();
    std::fs::write(ev2.path().join("replay.html"), "<html>ok</html>").unwrap();
    symlink(&secret_file, ev2.path().join("replay.md")).unwrap();

    let mut items2 = vec![SuiteItem {
        id: "sym2".into(),
        title: "sym2".into(),
        tags: Vec::new(),
        file: PathBuf::from("sym2.yaml"),
        status: SuiteStatus::Fail,
        summary: "boom".into(),
        evidence: None,
        replay: None,
        failed_step: None,
        forged_ip: false,
        retried_after_inconclusive: false,
        warning: None,
        formal: None,
        cause: None,
        phases: Default::default(),
        attempts: 2,
        duration_ms: 10,
        attempt_evidence_dir: Some(ev2.path().to_path_buf()),
        attempt_replay_html: Some(ev2.path().join("replay.html")),
        attempt_formal_report: None,
    }];

    collect_failed_replays(out.path(), &mut items2);
    assert_eq!(items2[0].replay, None);
    assert!(!out.path().join("replays/sym2.html").exists());
    assert!(!out.path().join("replays/sym2.md").exists());
}

#[test]
fn suite_markdown_redacts_jwts_neutralizes_mentions_and_caps_length() {
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
    let hostile = format!(
        "line1\r\n@admin #42 https://evil.test <script>alert(1)</script> | {jwt} {}",
        "x".repeat(500)
    );
    let out = run_scripted(&["a"], &[("a", &[Outcome::Fail, Outcome::Fail])], 1, None);
    let mut out = out;
    out.items[0].summary = hostile;
    out.items[0].forged_ip = true;
    out.forged_ip_specs = vec!["a".into()];

    let md = out.render_markdown();
    assert!(!md.contains(jwt), "JWT leaked into suite.md: {md}");
    assert!(md.contains("&lt;redacted-jwt&gt;"), "{md}");
    assert!(!md.contains("<script>"), "raw HTML leaked: {md}");
    assert!(!md.contains("@admin"), "mention not neutralized: {md}");
    assert!(!md.contains("#42"), "issue ref not neutralized: {md}");
    assert!(md.chars().count() <= MAX_SUITE_MARKDOWN_CHARS);

    let json_text = serialize_redacted_json(&out).unwrap();
    assert!(!json_text.contains(jwt), "JWT leaked into suite.json");
    assert!(json_text.contains("<redacted-jwt>"));
}

#[test]
fn extract_failed_step_handles_formal_violations() {
    let ev = tempfile::tempdir().unwrap();
    let steps = ev.path().join("steps.jsonl");
    std::fs::write(
            &steps,
            format!(
                "{}\n",
                json!({"step": 1, "type": "http", "name": "debit", "role": "proof", "verdict": "match", "detail": "status 200"})
            ),
        )
        .unwrap();

    let report = FormalReport {
        spec_path: "WalletLedger.tla".into(),
        cfg_path: Some("WalletLedger.cfg".into()),
        mode: crate::spec::FormalMode::Strict,
        status: FormalStatus::Invariant,
        verdict_effect: formal::VerdictEffect::Fail,
        message: "Invariant AvailableNeverNegative violated".into(),
        observations: 2,
        matched: 1,
        candidates: 1,
        declared_actions: vec!["OpenAndDebit".into()],
        covered_actions: vec!["OpenAndDebit".into()],
        inferred_actions: Vec::new(),
        simulated_actions: Vec::new(),
        behavior: Vec::new(),
        diagnostics: Some(formal::FormalDiagnostics {
            step_index: Some(1),
            step_name: Some("debit".into()),
            invariant_name: Some("AvailableNeverNegative".into()),
            ..Default::default()
        }),
        trace_jsonl: Vec::new(),
    };

    let failed = extract_failed_step(Some(ev.path()), Some(&steps), Some(&report)).unwrap();
    assert_eq!(failed.source, "formal");
    assert_eq!(failed.index, Some(1));
    assert_eq!(failed.name, "debit");
    assert_eq!(failed.kind, "invariant");
    assert!(failed.reason.contains("AvailableNeverNegative"));
}

#[cfg(unix)]
#[test]
fn collect_failed_replays_refuses_symlink_dirs_in_source_and_destination() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("replay.html"), "external html").unwrap();
    std::fs::write(outside.path().join("replay.md"), "external md").unwrap();

    // Source evidence directory contains a symlinked subdir pointing outside
    let ev = tempfile::tempdir().unwrap();
    symlink(outside.path(), ev.path().join("nested")).unwrap();

    let out = tempfile::tempdir().unwrap();
    let mut items = vec![SuiteItem {
        id: "dir-escape".into(),
        title: "dir-escape".into(),
        tags: Vec::new(),
        file: PathBuf::from("dir-escape.yaml"),
        status: SuiteStatus::Fail,
        summary: "boom".into(),
        evidence: None,
        replay: None,
        failed_step: None,
        forged_ip: false,
        retried_after_inconclusive: false,
        warning: None,
        formal: None,
        cause: None,
        phases: Default::default(),
        attempts: 2,
        duration_ms: 10,
        attempt_evidence_dir: Some(ev.path().to_path_buf()),
        attempt_replay_html: Some(ev.path().join("nested/replay.html")),
        attempt_formal_report: None,
    }];
    collect_failed_replays(out.path(), &mut items);
    assert_eq!(items[0].replay, None);
    assert!(!out.path().join("replays/dir-escape.html").exists());

    // Destination `<out>/replays` is itself a symlink escaping out_dir
    let ev_good = tempfile::tempdir().unwrap();
    std::fs::write(ev_good.path().join("replay.html"), "<html>ok</html>").unwrap();
    std::fs::write(ev_good.path().join("replay.md"), "# ok").unwrap();

    let out2 = tempfile::tempdir().unwrap();
    let dest_escape = tempfile::tempdir().unwrap();
    symlink(dest_escape.path(), out2.path().join("replays")).unwrap();

    let mut items2 = vec![SuiteItem {
        id: "dest-escape".into(),
        title: "dest-escape".into(),
        tags: Vec::new(),
        file: PathBuf::from("dest-escape.yaml"),
        status: SuiteStatus::Fail,
        summary: "boom".into(),
        evidence: None,
        replay: None,
        failed_step: None,
        forged_ip: false,
        retried_after_inconclusive: false,
        warning: None,
        formal: None,
        cause: None,
        phases: Default::default(),
        attempts: 2,
        duration_ms: 10,
        attempt_evidence_dir: Some(ev_good.path().to_path_buf()),
        attempt_replay_html: Some(ev_good.path().join("replay.html")),
        attempt_formal_report: None,
    }];
    collect_failed_replays(out2.path(), &mut items2);
    assert_eq!(items2[0].replay, None);
    assert!(!dest_escape.path().join("dest-escape.html").exists());
}

#[test]
fn execute_queue_with_state_initializes_reuses_and_drops_per_worker_state() {
    let created = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let reused_runs = Arc::new(AtomicUsize::new(0));

    struct WorkerGuard {
        runs: usize,
        dropped: Arc<AtomicUsize>,
    }
    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    let specs: Vec<LoadedSpec> = (1..=3)
        .map(|i| {
            let id = format!("spec-{i}");
            let spec = ReproductionSpec::parse_str(&format!(
                r#"
id: {id}
title: Spec {i}
source: test
steps:
  - type: http
    name: check
    service: api
    method: GET
    path: /ok
    expect:
      status: 200
"#
            ))
            .unwrap();
            LoadedSpec {
                id,
                file: PathBuf::from(format!("spec-{i}.yaml")),
                spec,
            }
        })
        .collect();

    let created_ref = Arc::clone(&created);
    let dropped_ref = Arc::clone(&dropped);
    let reused_ref = Arc::clone(&reused_runs);
    let items = execute_queue_with_state(
        &specs,
        1,
        None,
        || {
            created_ref.fetch_add(1, Ordering::SeqCst);
            WorkerGuard {
                runs: 0,
                dropped: Arc::clone(&dropped_ref),
            }
        },
        |state, loaded| {
            state.runs += 1;
            if state.runs > 1 {
                reused_ref.fetch_add(1, Ordering::SeqCst);
            }
            Attempt {
                outcome: Outcome::Pass,
                summary: format!("ok {}", loaded.id),
                evidence_dir: None,
                steps_file: None,
                replay_html: None,
                formal: None,
                formal_report: None,
                cause: None,
                phases: Default::default(),
                warning: None,
                reused_environment: false,
            }
        },
    );

    assert_eq!(items.len(), 3);
    assert!(items.iter().all(|i| i.status == SuiteStatus::Pass));
    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert_eq!(reused_runs.load(Ordering::SeqCst), 2);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

fn risked(
    action: &str,
    kind: formal::GapKind,
    score: usize,
    steps: Option<usize>,
) -> formal::ActionRisk {
    formal::ActionRisk {
        action: action.to_string(),
        kind,
        score: score as f64,
        guarded_by: (0..score).map(|i| format!("Inv{i}")).collect(),
        changes: vec!["balance".to_string()],
        watched_changes: usize::from(score > 0),
        witness_steps: steps,
        reason: format!("{action} reason"),
        next_step: format!("{action} next"),
    }
}

fn model_with_risk(spec: &str, actions: Vec<formal::ActionRisk>) -> FormalModelCoverage {
    FormalModelCoverage {
        spec: spec.to_string(),
        report: formal::ModelCoverageReport {
            spec_path: format!("{spec}.tla"),
            cfg_path: None,
            total_actions: actions.len(),
            covered_actions: Vec::new(),
            inferred_actions: Vec::new(),
            simulated_actions: Vec::new(),
            uncovered_actions: Vec::new(),
            coverage_pct: 0.0,
            budget: formal::WitnessBudget::default(),
            states_explored: 0,
        },
        priority: false,
        risk: Some(formal::ModelRisk {
            basis: formal::RiskBasis::default(),
            actions,
        }),
    }
}

fn output_with(coverage: Vec<FormalModelCoverage>) -> SuiteOutput {
    build_suite_output(
        None,
        PathBuf::from("specs"),
        PathBuf::from("out"),
        1,
        None,
        Duration::from_millis(1),
        Vec::new(),
        Vec::new(),
        coverage,
        Vec::new(),
    )
}

#[test]
fn uncovered_actions_of_all_models_are_listed_by_tier_then_risk() {
    use formal::GapKind::{RaiseBudget, ReviewModel, WriteSpec};
    let out = output_with(vec![
        model_with_risk(
            "B",
            vec![
                risked("Stuck", ReviewModel, 0, None),
                risked("Big", WriteSpec, 3, Some(4)),
            ],
        ),
        model_with_risk(
            "A",
            vec![
                risked("Slow", RaiseBudget, 0, None),
                risked("Quick", WriteSpec, 3, Some(2)),
                risked("Small", WriteSpec, 1, Some(1)),
                risked("Tie", WriteSpec, 3, Some(4)),
            ],
        ),
    ]);
    let order: Vec<(&str, &str)> = out
        .uncovered_by_risk
        .iter()
        .map(|g| (g.spec.as_str(), g.risk.action.as_str()))
        .collect();
    // What can be covered first (more invariants, then the shorter path, then the name of the action and of the model),
    // then what needs a bigger search, then what the model cannot fire.
    assert_eq!(
        order,
        [
            ("A", "Quick"),
            ("B", "Big"),
            ("A", "Tie"),
            ("A", "Small"),
            ("A", "Slow"),
            ("B", "Stuck")
        ]
    );
    assert_eq!(
        out.uncovered_by_risk
            .iter()
            .map(|g| g.rank)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6]
    );

    let md = out.render_markdown();
    let table = md
        .split("### Uncovered actions by risk")
        .nth(1)
        .expect("section");
    let quick = table.find("`Quick`").expect("Quick listed");
    assert!(quick < table.find("`Small`").expect("Small listed"));
    assert!(!table.split("\n### ").next().unwrap().contains("`Stuck`"));
    assert!(md.contains("4 can be covered now (4 listed above), 1 need a bigger witness search first, 1 cannot be fired"));

    let json = serialize_redacted_json(&out).unwrap();
    let back: SuiteOutput = serde_json::from_str(&json).unwrap();
    assert_eq!(back.uncovered_by_risk, out.uncovered_by_risk);
}

#[test]
fn a_report_without_risk_is_the_report_it_was() {
    let mut cov = model_with_risk("A", Vec::new());
    cov.risk = None;
    let out = output_with(vec![cov]);
    assert!(out.uncovered_by_risk.is_empty());
    assert!(!out.render_markdown().contains("by risk"));
    let json = serialize_redacted_json(&out).unwrap();
    assert!(!json.contains("uncovered_by_risk"));
    // A `suite.json` from before the ranking still reads.
    let back: SuiteOutput = serde_json::from_str(&json).unwrap();
    assert!(back.uncovered_by_risk.is_empty());
}

const MIN_CONFIG: &str = "version: 2\nservices:\n  api:\n    url: http://127.0.0.1:3000\n    healthcheck:\n      path: /health\n";

#[test]
fn a_marked_model_ranks_higher_but_never_above_what_cannot_be_covered_less() {
    use formal::GapKind::{RaiseBudget, WriteSpec};
    let build = |marked: bool| {
        let mut high = model_with_risk(
            "Marked",
            vec![
                risked("MarkedA", WriteSpec, 2, Some(3)),
                risked("MarkedSlow", RaiseBudget, 3, None),
            ],
        );
        if marked {
            high.priority = true;
            formal::mark_priority(high.risk.as_mut().unwrap());
        }
        let other = model_with_risk("Other", vec![risked("OtherA", WriteSpec, 3, Some(1))]);
        output_with(vec![high, other])
    };
    let names = |o: &SuiteOutput| {
        o.uncovered_by_risk
            .iter()
            .map(|g| g.risk.action.clone())
            .collect::<Vec<_>>()
    };

    // No mark: by score.
    let plain = build(false);
    assert_eq!(names(&plain), ["OtherA", "MarkedA", "MarkedSlow"]);
    assert!(
        plain
            .uncovered_by_risk
            .iter()
            .all(|g| !g.risk.reason.contains("marked"))
    );

    // Marked: its 2 counts as 4, above the other model's 3. What needs a bigger search stays
    // behind what can be covered now, whatever its score.
    let marked = build(true);
    assert_eq!(names(&marked), ["MarkedA", "OtherA", "MarkedSlow"]);
    let first = &marked.uncovered_by_risk[0];
    assert!(
        first.risk.reason.contains("marked as priority"),
        "{}",
        first.risk.reason
    );
    assert!(first.risk.reason.contains("counts 2 times"));
    assert_eq!(first.risk.score, 2.0, "the score shown is the model's own");
    let other = &marked.uncovered_by_risk[1];
    assert!(!other.risk.reason.contains("marked"));
    assert!(marked.render_markdown().contains("marked as priority"));

    let json = serialize_redacted_json(&marked).unwrap();
    assert!(json.contains("\"priority\": true"));
    assert!(
        !serialize_redacted_json(&plain)
            .unwrap()
            .contains("priority")
    );
}

#[test]
fn a_mark_on_a_model_that_is_not_there_is_refused() {
    let mut config = ProjectConfig::parse_str(MIN_CONFIG).unwrap();
    config.formal.priority_models = vec!["formal/Gone.tla".to_string()];
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("formal")).unwrap();
    std::fs::write(
        dir.path().join("formal/Here.tla"),
        "---- MODULE Here ----\n====\n",
    )
    .unwrap();
    let roots = [dir.path().to_path_buf()];

    let problems = formal::priority_model_problems(&config.formal, &roots);
    assert_eq!(problems.len(), 1);
    assert!(problems[0].contains("formal/Gone.tla"), "{}", problems[0]);

    config.formal.priority_models = vec!["./formal/Here.tla".to_string()];
    assert!(formal::priority_model_problems(&config.formal, &roots).is_empty());
    assert_eq!(
        formal::priority_model_files(&config.formal, &roots).len(),
        1
    );
}

#[test]
fn priority_models_are_checked_when_the_config_is_read() {
    let parse = |list: &str| {
        ProjectConfig::parse_str(&format!("{MIN_CONFIG}formal:\n  priority_models: {list}\n"))
    };
    assert!(parse("[formal/A.tla, formal/B.tla]").is_ok());
    assert!(
        parse("[formal/A.tla, ./formal/A.tla]")
            .unwrap_err()
            .to_string()
            .contains("more than once")
    );
    assert!(parse("[\"\"]").is_err());
    assert!(parse("[../A.tla]").is_err());
}
