use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::config::{FormalDefaults, ProjectConfig};
use crate::interleave::{InterleaveSummary, StepReach};
use crate::lifecycle::Workbench;
use crate::spec::{FormalMode, Step};
use crate::synthesize::{ActionMap, build_probe_formal_spec};

use super::driver::{CandidateTrace, EventPlan};
use super::report::build_explore_report;
use super::shrink::{FailureKind, Tried, shorten_tail};
use super::*;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn wallet_map_yaml() -> &'static str {
    r#"id_prefix: wallet-explore
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  initial:
    probes: [wallet_state]
    state:
      available:
        from: probe.wallet_state.available
        as: int
      status:
        t1:
          from: probe.wallet_state.status.t1
        t2:
          from: probe.wallet_state.status.t2
      debits:
        t1:
          from: probe.wallet_state.debits.t1
          as: int
        t2:
          from: probe.wallet_state.debits.t2
          as: int
      refunds:
        t1:
          from: probe.wallet_state.refunds.t1
          as: int
        t2:
          from: probe.wallet_state.refunds.t2
          as: int
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect: 200
  Approve:
    POST: wallet/tx/approve
    body: { tx: "{{param.0}}" }
    expect: 200
  FailAndReverse:
    POST: wallet/tx/fail
    body: { tx: "{{param.0}}" }
    expect: 200
  Refund:
    POST: wallet/tx/refund
    body: { tx: "{{param.0}}" }
    expect: 200
"#
}

fn wallet_action_map() -> ActionMap {
    ActionMap::parse_str(wallet_map_yaml()).unwrap()
}

/// The actions the events of `trace` run, without the forbidden calls.
fn called_actions(trace: &CandidateTrace) -> Vec<String> {
    let of = |event: &CandidateEvent| match event {
        CandidateEvent::Sequential { transition, .. } => vec![transition.action.clone()],
        CandidateEvent::ConcurrentBurst { transitions, .. } => {
            transitions.iter().map(|t| t.action.clone()).collect()
        }
        CandidateEvent::Forbidden { .. } => vec![],
    };
    trace.events.iter().flat_map(of).collect()
}

#[test]
fn splitmix64_is_deterministic_per_seed_and_distinct_across_seeds() {
    let mut a = SplitMix64::new(42);
    let mut b = SplitMix64::new(42);
    let mut c = SplitMix64::new(43);

    let seq_a: Vec<u64> = (0..32).map(|_| a.next_u64()).collect();
    let seq_b: Vec<u64> = (0..32).map(|_| b.next_u64()).collect();
    let seq_c: Vec<u64> = (0..32).map(|_| c.next_u64()).collect();

    assert_eq!(seq_a, seq_b);
    assert_ne!(seq_a, seq_c);

    for _ in 0..100 {
        let f = a.next_f64();
        assert!((0.0..1.0).contains(&f));
        let r = a.gen_range(7);
        assert!(r < 7);
    }
}

#[test]
fn coverage_guided_selection_reaches_all_wallet_ledger_actions() {
    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let action_map = wallet_action_map();
    let probe_formal = build_probe_formal_spec(&wallet_tla, None, &action_map).unwrap();
    let search_roots = vec![wallet_tla.parent().unwrap().to_path_buf()];

    let driver = ModelDriver::spawn(
        probe_formal,
        FormalDefaults::default(),
        search_roots.clone(),
        &action_map,
        7,
    )
    .unwrap();

    assert_eq!(
        driver.info.declared_actions,
        vec!["Approve", "FailAndReverse", "OpenAndDebit", "Refund"]
    );

    let mut covered: BTreeSet<String> = BTreeSet::new();
    let mut unique_states: HashSet<u64> = HashSet::new();
    let mut saw_concurrent = false;

    for iter in 1..=12 {
        let trace = driver.generate_trace(8, 0.35, &covered).unwrap();
        assert!(!trace.events.is_empty());
        unique_states.extend(&trace.visited_state_hashes);
        for ev in &trace.events {
            if matches!(ev, CandidateEvent::ConcurrentBurst { .. }) {
                saw_concurrent = true;
            }
        }
        covered.extend(called_actions(&trace));

        // Every generated trace must compile to a valid ReproductionSpec YAML!
        let compiled = compile_candidate_trace(
            &trace,
            &action_map,
            &format!("test-iter-{iter}"),
            "test",
            None,
            &search_roots,
        )
        .unwrap();
        assert_eq!(
            compiled.spec.formal.as_ref().unwrap().mode,
            FormalMode::Strict
        );
        assert!(ReproductionSpec::parse_str(&compiled.yaml).is_ok());
    }

    assert_eq!(covered.len(), 4, "covered: {covered:?}");
    assert!(
        unique_states.len() >= 5,
        "unique_states={}",
        unique_states.len()
    );
    assert!(saw_concurrent, "expected at least one concurrent burst");
}

#[test]
fn explore_report_json_markdown_and_exit_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let declared = vec![
        "Approve".to_string(),
        "FailAndReverse".to_string(),
        "OpenAndDebit".to_string(),
        "Refund".to_string(),
    ];
    let map = wallet_action_map();
    let seen = SeenActions {
        covered: declared.iter().cloned().collect(),
        ..SeenActions::default()
    };

    // Clean pass -> exit 0
    let pass_report = build_explore_report(
        "WalletLedger.tla".to_string(),
        42,
        12,
        19,
        &declared,
        &map,
        &seen,
        12,
        Vec::new(),
        9,
        Duration::from_millis(840),
        Vec::new(),
        tmp.path().to_path_buf(),
    );
    assert_eq!(pass_report.exit_code(), crate::exit::EXIT_OK);
    assert_eq!(pass_report.coverage_pct, 100.0);
    assert!(pass_report.uncovered_actions.is_empty());

    // A walk that reads does not hide the ones that did not, and only all of them change the result.
    let some = ExploreReport {
        read_nothing: 11,
        ..pass_report.clone()
    }
    .with_own_warnings();
    assert_eq!(some.exit_code(), crate::exit::EXIT_OK);
    assert!(some.warnings[0].starts_with("11 of 12 walks that passed read nothing"));
    assert!(
        some.render_markdown()
            .contains("| Warning | 11 of 12 walks")
    );
    let none = ExploreReport {
        read_nothing: 12,
        ..pass_report.clone()
    };
    assert_eq!(none.exit_code(), crate::exit::EXIT_INCONCLUSIVE);
    // The test did it all: the result is as before, and says so.
    let own = ExploreReport {
        covered_actions: Vec::new(),
        ..pass_report.clone()
    }
    .with_own_warnings();
    assert_eq!(own.exit_code(), crate::exit::EXIT_OK);
    assert!(own.warnings[0].starts_with("no action was seen done by the service"));
    assert!(own.warnings[0].ends_with("`gaps` says why"));
    assert!(
        own.render_markdown()
            .contains("PASS (no bugs discovered, and no action seen done")
    );

    // `--interleave`: the reach of every search is added, and said once, not once per run.
    let reach = |tried, total, at_least| InterleaveSummary {
        schedules: 6,
        orders: 6,
        bursts: Vec::new(),
        reach: vec![StepReach {
            step: "both".to_string(),
            switches_tried: tried,
            switches_total: total,
            total_at_least: at_least,
        }],
    };
    let mut totals = InterleaveTotals::default();
    totals.add(&reach(5, 54, false));
    totals.add(&reach(3, 10, true));
    // A run whose order was not controlled stopped at its first schedule: it adds no reach, and
    // no advice to raise `--interleave`.
    let mut stopped = reach(0, 0, true);
    stopped.bursts = vec![
        serde_json::from_value(serde_json::json!({
            "step": "both", "order": [1], "connections": 1, "together": 1, "lock_waits": 0,
            "uncontrolled": "only 1 connection reached the database"
        }))
        .unwrap(),
    ];
    let mut only_stopped = InterleaveTotals::default();
    only_stopped.add(&stopped);
    assert_eq!(only_stopped.schedules, 6);
    assert!(only_stopped.complete(), "{only_stopped:?}");
    assert_eq!((totals.switches_tried, totals.switches_total), (8, 64));
    assert!(totals.total_at_least && !totals.complete());
    let mut interleaved = pass_report.clone();
    interleaved.interleave = Some(totals);
    let md = interleaved.render_markdown();
    assert_eq!(md.matches("single switches").count(), 1, "{md}");
    assert!(md.contains("only 8 of at least 64 single switches"), "{md}");
    let json: Value =
        serde_json::from_str(&serialize_redacted_json(&interleaved).unwrap()).unwrap();
    assert_eq!(json["interleave"]["switches_tried"], 8);
    assert_eq!(json["interleave"]["switches_total"], 64);
    assert_eq!(json["interleave"]["total_at_least"], true);
    // Everything tried: no note, and no `total_at_least` in the JSON.
    let mut all = InterleaveTotals::default();
    all.add(&reach(53, 53, false));
    assert!(all.complete());
    interleaved.interleave = Some(all);
    assert!(!interleaved.render_markdown().contains("single switches"));
    let json: Value =
        serde_json::from_str(&serialize_redacted_json(&interleaved).unwrap()).unwrap();
    assert!(json["interleave"].get("total_at_least").is_none());

    // Bug found -> exit 1
    let bug_report = build_explore_report(
            "WalletLedger.tla".to_string(),
            7,
            4,
            11,
            &declared,
            &map,
            &seen,
            3,
            Vec::new(),
            0,
            Duration::from_millis(1200),
            vec![ShrunkRepro {
                id: "bug-1".to_string(),
                original_steps: 6,
                shrunk_steps: 2,
                kind: "formal_invariant".to_string(),
                summary: "Invariant AvailableNeverNegative violated (jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig)"
                    .to_string(),
                yaml_path: "repro-1.yaml".to_string(),
                replay_path: Some("repro-1-replay.html".to_string()),
                formal_status: Some("invariant".to_string()),
                invariant_name: Some("AvailableNeverNegative".to_string()),
            }],
            tmp.path().to_path_buf(),
        );
    assert_eq!(bug_report.exit_code(), crate::exit::EXIT_FAIL);

    let json_str = serialize_redacted_json(&bug_report).unwrap();
    assert!(!json_str.contains("eyJhbGci"));
    assert!(json_str.contains("<redacted-jwt>"));
    let parsed: Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(parsed["spec"], "WalletLedger.tla");
    assert_eq!(parsed["seed"], 7);
    assert_eq!(parsed["iterations"], 4);
    assert_eq!(parsed["unique_states"], 11);
    assert_eq!(parsed["total_actions"], 4);
    assert_eq!(parsed["coverage_pct"], 100.0);
    assert_eq!(parsed["bugs_found"], 1);
    assert_eq!(parsed["inconclusive_runs"], 0);
    assert_eq!(parsed["shrunk_repros"][0]["id"], "bug-1");
    assert_eq!(parsed["shrunk_repros"][0]["original_steps"], 6);
    assert_eq!(parsed["shrunk_repros"][0]["shrunk_steps"], 2);
    assert_eq!(parsed["shrunk_repros"][0]["kind"], "formal_invariant");
    assert_eq!(parsed["shrunk_repros"][0]["yaml_path"], "repro-1.yaml");
    assert_eq!(
        parsed["shrunk_repros"][0]["replay_path"],
        "repro-1-replay.html"
    );
    assert_eq!(parsed["shrunk_repros"][0]["formal_status"], "invariant");
    assert_eq!(
        parsed["shrunk_repros"][0]["invariant_name"],
        "AvailableNeverNegative"
    );

    let md = bug_report.render_markdown();
    assert!(md.contains("Anabasis Explore Report"));
    assert!(md.contains("6 → 2"));
    assert!(md.contains("AvailableNeverNegative"));
    assert!(md.contains("repro-1.yaml"));
    assert!(md.contains("repro-1-replay.html"));
    assert!(!md.contains("eyJhbGci"));

    // What a call was answered says why it is not covered.
    let refused = SeenActions {
        answers: [
            ("Approve".to_string(), (8, 8)),
            ("Refund".to_string(), (3, 1)),
            ("OpenAndDebit".to_string(), (1, 1)),
        ]
        .into(),
        ..SeenActions::default()
    };
    let out = tmp.path().to_path_buf();
    let time = Duration::from_millis(1);
    let gaps = build_explore_report(
        "W.tla".to_string(),
        1,
        8,
        0,
        &declared,
        &map,
        &refused,
        8,
        Vec::new(),
        0,
        time,
        Vec::new(),
        out,
    )
    .gaps;
    let reason = |action: &str| &gaps.iter().find(|g| g.action == action).unwrap().reason;
    assert!(reason("Approve").starts_with("called 8 times, refused every time"));
    assert!(reason("OpenAndDebit").starts_with("called once, refused every time"));
    assert!(reason("Refund").starts_with("called 3 times, refused 1,"));
    assert!(reason("FailAndReverse").contains("raise --iterations"));

    // All inconclusive -> exit 2
    let inc_report = build_explore_report(
        "WalletLedger.tla".to_string(),
        42,
        3,
        0,
        &declared,
        &map,
        &SeenActions::default(),
        0,
        no_answers(Cause::Environment, 3),
        0,
        Duration::from_millis(50),
        Vec::new(),
        tmp.path().to_path_buf(),
    );
    assert_eq!(inc_report.exit_code(), crate::exit::EXIT_INCONCLUSIVE);
}

#[test]
fn validate_explore_options_rejects_invalid_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = ProjectConfig::parse_str(
        r#"version: 2
services:
  wallet:
    url: http://127.0.0.1:18090
"#,
    )
    .unwrap();
    let wb = Workbench::from_config(cfg, tmp.path().to_path_buf(), None, None, None).unwrap();
    let dummy = tmp.path().join("dummy");

    let base = ExploreOptions {
        spec: &dummy,
        cfg: None,
        map: &dummy,
        sha: None,
        iterations: 5,
        max_depth: 4,
        seed: 42,
        concurrency: 0.35,
        max_bugs: 1,
        shrink_budget: 10,
        interleave: 0,
        swarm: false,
        require: &[],
        budget_min: None,
        allow_unanswered: AllowUnanswered::default(),
        out_dir: None,
    };
    assert!(validate_explore_options(&wb, &base).is_ok());

    let mut bad = base.clone();
    bad.iterations = 0;
    assert!(validate_explore_options(&wb, &bad).is_err());

    let mut bad = base.clone();
    bad.max_depth = 0;
    assert!(validate_explore_options(&wb, &bad).is_err());

    let mut bad = base.clone();
    bad.concurrency = -0.1;
    assert!(validate_explore_options(&wb, &bad).is_err());

    let mut bad = base.clone();
    bad.concurrency = 1.1;
    assert!(validate_explore_options(&wb, &bad).is_err());

    let mut bad = base.clone();
    bad.concurrency = f64::NAN;
    assert!(validate_explore_options(&wb, &bad).is_err());

    let mut bad = base.clone();
    bad.max_bugs = 0;
    assert!(validate_explore_options(&wb, &bad).is_err());

    let mut bad = base;
    bad.sha = Some("HEAD");
    assert!(validate_explore_options(&wb, &bad).is_err());
}

#[test]
fn reground_trace_recalculates_states_and_rejects_invalid_deletions() {
    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let action_map = wallet_action_map();
    let probe_formal = build_probe_formal_spec(&wallet_tla, None, &action_map).unwrap();
    let search_roots = vec![wallet_tla.parent().unwrap().to_path_buf()];

    let driver = ModelDriver::spawn(
        probe_formal,
        FormalDefaults::default(),
        search_roots,
        &action_map,
        99,
    )
    .unwrap();

    // Find a trace with at least 3 sequential steps where we can test prefix + invalid deletion.
    let mut covered = BTreeSet::new();
    let mut chosen = None;
    for _ in 0..10 {
        let tr = driver.generate_trace(6, 0.0, &covered).unwrap();
        covered.extend(called_actions(&tr));
        if tr.events.len() >= 3 {
            chosen = Some(tr);
            break;
        }
    }
    let tr = chosen.expect("expected sequential trace of length >= 3");
    let plans = tr.event_plans();

    // Prefix of length 1 must re-ground cleanly.
    let p1 = driver
        .reground_trace(tr.init_index, plans[..1].to_vec())
        .unwrap()
        .expect("prefix 1 must be valid");
    assert_eq!(p1.events.len(), 1);

    // Full plan must re-ground cleanly.
    let full = driver
        .reground_trace(tr.init_index, plans.clone())
        .unwrap()
        .expect("full plan must be valid");
    assert_eq!(full.events.len(), tr.events.len());

    // FailureKind shrink preservation rules.
    let inv_a = FailureKind::FormalInvariant(Some("AvailableNeverNegative".to_string()));
    let inv_b = FailureKind::FormalInvariant(Some("RefundAtMostOnce".to_string()));
    assert!(inv_a.matches_for_shrink(&inv_a));
    assert!(!inv_a.matches_for_shrink(&inv_b));
    assert!(!inv_a.matches_for_shrink(&FailureKind::ConcreteProof));
    assert!(FailureKind::FormalMismatch.matches_for_shrink(&FailureKind::FormalMismatch));
    assert!(FailureKind::FormalMismatch.matches_for_shrink(&inv_a));
    assert!(!FailureKind::FormalMismatch.matches_for_shrink(&FailureKind::ConcreteProof));
    assert!(FailureKind::ConcreteProof.matches_for_shrink(&FailureKind::ConcreteProof));
}

/// Whether `burst` is one that has to work whatever the order, after the action `first`.
fn commutes(tla: &Path, cfg: &str, map: &ActionMap, first: Option<&str>, burst: [&str; 3]) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("model.cfg");
    std::fs::write(&cfg_path, format!("SPECIFICATION Spec\n{cfg}\n")).unwrap();
    let driver = ModelDriver::spawn(
        build_probe_formal_spec(tla, Some(&cfg_path), map).unwrap(),
        FormalDefaults::default(),
        vec![tla.parent().unwrap().to_path_buf()],
        map,
        7,
    )
    .unwrap();
    let mut found = BTreeMap::new();
    for _ in 0..100 {
        let trace = driver.generate_trace(6, 0.0, &BTreeSet::new()).unwrap();
        for event in trace.events {
            if let CandidateEvent::Sequential {
                act_idx,
                transition,
                ..
            } = event
            {
                found.insert(transition.action_label.unwrap(), act_idx);
            }
        }
    }
    let mut plan: Vec<EventPlan> = (first.iter())
        .map(|label| EventPlan::Sequential {
            act_idx: found[*label],
        })
        .collect();
    plan.push(EventPlan::ConcurrentBurst {
        act_indices: burst.iter().map(|label| found[*label]).collect(),
        commuting: true,
    });
    let trace = (driver.reground_trace(0, plan).unwrap()).expect("each action is enabled");
    matches!(
        trace.events.last(),
        Some(CandidateEvent::ConcurrentBurst {
            commuting: true,
            ..
        })
    )
}

/// Three requests are sent together: the service may take them in any of six orders.
#[test]
fn a_burst_of_three_commutes_only_when_every_order_works() {
    let tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let with = |balance: u32| {
        let cfg =
            format!("CONSTANTS Txs = {{t1, t2, t3}} Amount = 3 Fee = 1 InitialBalance = {balance}");
        let burst = ["OpenAndDebit(t1)", "FailAndReverse(t2)", "OpenAndDebit(t3)"];
        let first = Some("OpenAndDebit(t2)");
        commutes(&tla, &cfg, &wallet_action_map(), first, burst)
    };
    // After t2 opens there is money for t1 and t3, or for one of them until t2 is reversed: then
    // it works in the order of the burst and in the opposite one, and not in "t1, t3, t2".
    assert!(with(12));
    assert!(!with(8));
}

#[test]
fn a_burst_of_three_commutes_only_when_every_order_ends_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let tla = dir.path().join("Three.tla");
    let map = r#"
id_prefix: three
requires: { services: [svc] }
formal:
  probes: { state: { type: http, service: svc, method: GET, path: /state } }
  initial: { probes: [state], state: { x: { from: probe.state.x, as: int } } }
calls:
  A: { POST: svc/a, expect: 200 }
  B: { POST: svc/b, expect: 200 }
  C: { POST: svc/c, expect: 200 }
"#;
    let map = ActionMap::parse_str(map).unwrap();
    // Every order works. `late` is what A writes when it comes after B and before C.
    let with = |late: u32| {
        let model = format!(
            "---- MODULE Three ----\nEXTENDS Integers\nVARIABLES a, b, c, x\n\
             Init == a = 0 /\\ b = 0 /\\ c = 0 /\\ x = 0\n\
             A == a = 0 /\\ a' = 1 /\\ x' = (IF b = 1 /\\ c = 0 THEN {late} ELSE 0) /\\ UNCHANGED <<b, c>>\n\
             B == b = 0 /\\ b' = 1 /\\ UNCHANGED <<a, c, x>>\n\
             C == c = 0 /\\ c' = 1 /\\ UNCHANGED <<a, b, x>>\n\
             Next == A \\/ B \\/ C\nSpec == Init /\\ [][Next]_<<a, b, c, x>>\n====\n"
        );
        std::fs::write(&tla, model).unwrap();
        commutes(&tla, "", &map, None, ["A", "B", "C"])
    };
    assert!(with(0));
    assert!(!with(9));
}

#[test]
fn compile_candidate_trace_preserves_observe_defaults_without_duplicating_state() {
    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let action_map = ActionMap::parse_str(
        r#"
id_prefix: wallet-dry-explore
source: examples/python-wallet/WalletLedger.tla
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
      status:
        t1: { from: probe.wallet_state.status.t1 }
        t2: { from: probe.wallet_state.status.t2 }
  initial:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect: 200
    observe:
      probes: [wallet_state]
      state:
        available: { from: probe.wallet_state.available, as: int }
  Approve:
    POST: wallet/tx/approve
    body: { tx: "{{param.0}}" }
    expect: 200
"#,
    )
    .unwrap();

    let probe_formal = build_probe_formal_spec(&wallet_tla, None, &action_map).unwrap();
    let search_roots = vec![wallet_tla.parent().unwrap().to_path_buf()];
    let driver = ModelDriver::spawn(
        probe_formal,
        FormalDefaults::default(),
        search_roots.clone(),
        &action_map,
        13,
    )
    .unwrap();

    let covered = BTreeSet::new();
    let mut saw_concurrent = false;
    for _ in 0..8 {
        let tr = driver.generate_trace(4, 1.0, &covered).unwrap();
        let compiled = compile_candidate_trace(
            &tr,
            &action_map,
            "explore-dry-test",
            "DRY explore candidate",
            None,
            &search_roots,
        )
        .unwrap();
        assert!(
            compiled.yaml.contains("observe_defaults:"),
            "missing observe_defaults:\n{}",
            compiled.yaml
        );
        assert_eq!(
            compiled
                .yaml
                .matches("probe.wallet_state.available")
                .count(),
            1,
            "available projection duplicated in explore YAML:\n{}",
            compiled.yaml
        );
        let formal = compiled.spec.formal.as_ref().unwrap();
        assert!(formal.initial.as_ref().unwrap().probes.is_empty());
        assert!(formal.initial.as_ref().unwrap().state.is_empty());
        for step in &compiled.spec.steps {
            if matches!(step, Step::HttpConcurrent(_)) {
                saw_concurrent = true;
            }
            let obs = step.observe().expect("step observe");
            assert!(
                obs.probes.is_empty(),
                "step '{}' duplicated probes",
                step.name()
            );
            assert!(
                obs.state.is_empty(),
                "step '{}' duplicated state",
                step.name()
            );
        }
        if saw_concurrent {
            break;
        }
    }
    assert!(
        saw_concurrent,
        "expected at least one concurrent burst trace"
    );
}

/// `Book` and `Reject` are the two outcomes of one request, `Reject` checks a value that only its
/// next state has, `Cancel` needs the id that `Book`
/// saves, and `Release` is only bounded to keep the model small.
const BOOKING_TLA: &str = r#"---- MODULE Booking ----
EXTENDS Naturals
VARIABLES state, free, reason
Init == state = "NEW" /\ free = 0 /\ reason = [s \in {} |-> 0]
Release == free < 1 /\ free' = free + 1 /\ UNCHANGED <<state, reason>>
Book ==
    /\ state = "NEW"
    /\ free > 0
    /\ state' = "BOOKED"
    /\ free' = free - 1
    /\ UNCHANGED reason
Reject ==
    /\ state = "NEW"
    /\ free = 0
    /\ state' = "REJECTED"
    /\ reason' = [s \in {"REJECTED"} |-> "full"]
    /\ UNCHANGED free
Cancel == state = "BOOKED" /\ state' = "CANCELLED" /\ UNCHANGED <<free, reason>>
Next == Release \/ Book \/ Reject \/ Cancel
Spec == Init /\ [][Next]_<<state, free, reason>>
====
"#;

const BOOKING_MAP: &str = r#"
id_prefix: booking
requires: { services: [api] }
formal:
  probes:
    booking: { type: http, service: api, method: GET, path: /state }
    receipt: { type: http, service: api, method: GET, path: "/receipt/{{id}}" }
  initial:
    probes: [booking]
    state: { free: { from: probe.booking.free } }
calls:
  Release: { POST: api/release, expect: 200, try_forbidden: false }
  Book:
    refused: [409, 423]
    POST: api/book
    expect: { status: 201, body: [{ path: id, exists: true }] }
    save: { id: id }
    observe:
      probes: [booking]
      state: { state: { from: probe.booking.state }, free: 0 }
  Reject:
    POST: api/book
    expect: { status: 409, body: [{ path: was, equals: "{{state.reason.REJECTED}}" }] }
  Cancel:
    effect_optional: true
    DELETE: "api/book/{{id}}"
    expect: 200
    observe:
      probes: [receipt]
      state: { state: { from: "probe.receipt.{{id}}.state" } }
"#;

#[test]
fn a_forbidden_call_is_one_the_api_has_to_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let tla = dir.path().join("Booking.tla");
    std::fs::write(&tla, BOOKING_TLA).unwrap();
    std::fs::write(tla.with_extension("cfg"), "SPECIFICATION Spec\n").unwrap();
    let map = ActionMap::parse_str(BOOKING_MAP).unwrap();
    let roots = vec![dir.path().to_path_buf()];
    let formal = build_probe_formal_spec(&tla, None, &map).unwrap();
    let driver =
        ModelDriver::spawn(formal, FormalDefaults::default(), roots.clone(), &map, 3).unwrap();

    let mut tried: BTreeSet<(String, String)> = BTreeSet::new();
    let mut reasons = BTreeSet::new();
    for _ in 0..60 {
        let trace = driver.generate_trace(5, 0.0, &BTreeSet::new()).unwrap();
        for event in &trace.events {
            if let CandidateEvent::Forbidden {
                transition, reason, ..
            } = event
            {
                assert_eq!(transition.state, transition.prev_state);
                let state = transition.state["state"].as_str().unwrap();
                tried.insert((transition.action.clone(), state.to_string()));
                reasons.insert(reason.clone());
            }
        }

        let compiled = compile_candidate_trace(&trace, &map, "booking", "t", None, &roots).unwrap();
        let mut booked = false;
        for step in &compiled.spec.steps {
            let Step::Http(http) = step else { continue };
            if !http.name.starts_with("forbidden-") {
                booked |= http.path == "/book" && !http.save.is_empty();
                continue;
            }
            assert!(http.save.is_empty() && http.expect.body.is_empty());
            let obs = http.observe.as_ref().unwrap();
            let entry = obs.burst[0].as_ref().unwrap();
            let accepts = |s: u16| http.expect.status.accepts(s);
            assert!(accepts(200) && accepts(409) && !accepts(500));
            // A constant says what the state is after the action, so it is not kept.
            assert_eq!(obs.state["free"]["from"], "probe.booking.free");
            if entry.action == "Book" {
                assert!(!accepts(404));
                assert_eq!(entry.refused.as_deref(), Some(&[409, 423][..]));
                assert_eq!(obs.probes, ["booking"]);
            } else if entry.action == "Reject" {
                // Its own answer is the 409, which does not tell that it did not happen.
                assert_eq!(entry.happened(409), None);
                assert_eq!(entry.refused.as_deref(), Some(&[][..]));
            } else {
                assert!(booked, "the id is only known after a booking");
                assert!(entry.effect_optional);
                assert_eq!(obs.probes, ["booking", "receipt"]);
                assert_eq!(obs.state["state"]["from"], "probe.receipt.{{id}}.state");
            }
        }
    }
    let tried: Vec<_> = tried.iter().map(|(a, s)| (&**a, &**s)).collect();
    assert_eq!(
        tried,
        [
            ("Book", "BOOKED"),
            ("Book", "CANCELLED"),
            ("Book", "REJECTED"),
            ("Cancel", "CANCELLED"),
            ("Reject", "REJECTED"),
        ],
        "never in NEW, where `Book` and `Reject` are one request"
    );
    let guard = r#"with state = "REJECTED", where the model forbids it (state = "NEW" is false)"#;
    assert!(reasons.contains(guard), "{reasons:#?}");
}

#[test]
fn no_call_is_made_when_no_status_is_a_refusal() {
    let map = |refused: &str| {
        let mut map = wallet_action_map();
        let list: Vec<u16> = serde_yaml::from_str(refused).unwrap();
        for tpl in map.actions.values_mut() {
            tpl.refused = Some(list.clone());
        }
        map
    };
    let calls = |map: &ActionMap| {
        let tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
        let formal = build_probe_formal_spec(&tla, None, map).unwrap();
        let roots = vec![tla.parent().unwrap().to_path_buf()];
        let driver = ModelDriver::spawn(formal, FormalDefaults::default(), roots, map, 1).unwrap();
        let trace = |_| driver.generate_trace(6, 0.0, &BTreeSet::new()).unwrap();
        (0..5)
            .map(trace)
            .map(|t| t.forbidden_calls())
            .sum::<usize>()
    };
    assert!(calls(&map("[409]")) > 0);
    assert_eq!(calls(&map("[]")), 0);
}

#[test]
fn a_walk_goes_through_internal_actions_and_forbids_nothing_they_may_allow() {
    let tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let map = r#"
requires: { services: [wallet] }
formal:
  probes:
    wallet_state: { type: http, service: wallet, method: GET, path: /state }
  initial: { probes: [wallet_state], state: { available: { from: probe.wallet_state.available } } }
calls:
  OpenAndDebit: { POST: wallet/tx/open, body: { tx: "{{param.0}}" }, expect: 200 }
  Refund: { POST: wallet/tx/refund, body: { tx: "{{param.0}}" }, expect: 200 }
internal: [Approve]
"#;
    let map = ActionMap::parse_str(map).unwrap();
    let formal = build_probe_formal_spec(&tla, None, &map).unwrap();
    let roots = vec![tla.parent().unwrap().to_path_buf()];
    let driver =
        ModelDriver::spawn(formal, FormalDefaults::default(), roots.clone(), &map, 5).unwrap();
    let (mut refunds, mut forbidden) = (0, BTreeSet::new());
    for _ in 0..40 {
        let trace = driver.generate_trace(6, 0.3, &BTreeSet::new()).unwrap();
        let called = called_actions(&trace);
        assert!(called.last().is_none_or(|a| a != "Approve"), "{called:?}");
        refunds += called.iter().filter(|a| *a == "Refund").count();
        for pair in trace.events.windows(2) {
            if let [
                CandidateEvent::Sequential { transition, .. },
                CandidateEvent::Forbidden { .. },
            ] = pair
            {
                assert_ne!(transition.action, "Approve", "it may not have happened yet");
            }
        }
        for event in &trace.events {
            if let CandidateEvent::Forbidden { transition, .. } = event {
                let status = &transition.state["status"][transition.params[0].as_str().unwrap()];
                forbidden.insert(format!(
                    "{} {}",
                    transition.action,
                    status.as_str().unwrap()
                ));
            }
        }
        let compiled = compile_candidate_trace(&trace, &map, "x", "t", None, &roots).unwrap();
        for step in &compiled.spec.steps {
            assert!(!step.name().contains("approve"), "{}", step.name());
        }
        let formal = compiled.spec.formal.unwrap();
        assert_eq!(formal.hidden_actions, ["Approve"]);
    }
    assert!(refunds > 0, "only reachable through the approval");
    // The service may have approved a `PROCESSING` transaction by the time a refund is asked for,
    // and nothing shows it `APPROVED`.
    let expected = [
        "OpenAndDebit PROCESSING",
        "OpenAndDebit REFUNDED",
        "Refund NONE",
        "Refund REFUNDED",
    ];
    assert_eq!(forbidden.iter().collect::<Vec<_>>(), expected);
}

#[test]
fn a_call_that_an_internal_action_may_disable_is_judged_by_its_answer() {
    let tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let map = r#"
requires: { services: [wallet] }
formal:
  probes:
    wallet_state: { type: http, service: wallet, method: GET, path: /state }
  initial: { probes: [wallet_state], state: { available: { from: probe.wallet_state.available } } }
calls:
  OpenAndDebit: { POST: wallet/tx/open, body: { tx: "{{param.0}}" }, expect: 200 }
  FailAndReverse:
    POST: wallet/tx/fail
    body: { tx: "{{param.0}}" }
    expect: 200
    observe:
      probes: [wallet_state]
      state:
        available: { from: probe.wallet_state.available }
        status: { "{{param.0}}": FAILED, "...": 0 }
        refunds: { from: step.refunds }
internal: [Approve]
"#;
    let map = ActionMap::parse_str(map).unwrap();
    let formal = build_probe_formal_spec(&tla, None, &map).unwrap();
    let roots = vec![tla.parent().unwrap().to_path_buf()];
    let driver =
        ModelDriver::spawn(formal, FormalDefaults::default(), roots.clone(), &map, 5).unwrap();
    let mut seen = 0;
    for _ in 0..40 {
        let trace = driver.generate_trace(6, 0.3, &BTreeSet::new()).unwrap();
        let compiled = compile_candidate_trace(&trace, &map, "x", "t", None, &roots).unwrap();
        for step in &compiled.spec.steps {
            if !step.name().contains("fail") || step.name().starts_with("forbidden") {
                continue;
            }
            seen += 1;
            let status = match step {
                Step::Http(http) => &http.expect.status,
                Step::HttpConcurrent(burst) => &burst.expect.status,
                other => panic!("{other:?}"),
            };
            assert!(status.accepts(200) && status.accepts(409) && !status.accepts(500));
            let observe = step.observe().unwrap();
            if let Step::Http(_) = step {
                // The rest describes a success.
                assert_eq!(observe.state.keys().collect::<Vec<_>>(), ["available"]);
            }
            let burst = &observe.burst;
            assert!(
                burst
                    .iter()
                    .flatten()
                    .all(|b| b.happened(409) == Some(false))
            );
        }
        let again = driver
            .reground_trace(trace.init_index, trace.event_plans())
            .unwrap();
        assert_eq!(again.unwrap().events.len(), trace.events.len());
    }
    assert!(seen > 0);
}

#[test]
fn a_required_action_that_the_service_was_not_seen_doing_is_not_green() {
    let declared: Vec<String> = ["Approve", "FailAndReverse", "OpenAndDebit", "Refund"]
        .map(String::from)
        .to_vec();
    let map = wallet_action_map();
    let tmp = tempfile::tempdir().unwrap();
    let build = |seen: &SeenActions| {
        build_explore_report(
            "W.tla".to_string(),
            1,
            8,
            3,
            &declared,
            &map,
            seen,
            8,
            Vec::new(),
            0,
            Duration::from_millis(1),
            Vec::new(),
            tmp.path().to_path_buf(),
        )
    };
    // Every run conformed, and none of them showed the service doing `Refund`: it was only
    // inferred. Without `--require` this is green.
    let seen = SeenActions {
        covered: ["Approve", "FailAndReverse", "OpenAndDebit"]
            .map(String::from)
            .into(),
        inferred: ["Refund".to_string()].into(),
        ..SeenActions::default()
    };
    let plain = build(&seen);
    assert_eq!(plain.exit_code(), crate::exit::EXIT_OK);

    let required = ["Refund".to_string(), "OpenAndDebit".to_string()];
    let report = build(&seen).require(&required);
    assert_eq!(report.exit_code(), crate::exit::EXIT_NOT_OBSERVED);
    assert_eq!(report.missing_required.len(), 1);
    assert_eq!(report.missing_required[0].action, "Refund");
    assert_eq!(
        report.missing_required[0].reason,
        "only inferred: no value read shows what it did"
    );
    let md = report.render_markdown();
    assert!(md.contains("NOT GREEN"), "{md}");
    assert!(md.contains("Required Actions Not Seen"), "{md}");
    let json: Value = serde_json::from_str(&serialize_redacted_json(&report).unwrap()).unwrap();
    assert_eq!(json["missing_required"][0]["action"], "Refund");
    assert_eq!(json["required_actions"], serde_json::json!(required));

    // A simulated action is not a service doing it either.
    let simulated = SeenActions {
        simulated: ["Refund".to_string()].into(),
        covered: seen.covered.clone(),
        ..SeenActions::default()
    };
    let report = build(&simulated).require(&required);
    assert_eq!(report.exit_code(), crate::exit::EXIT_NOT_OBSERVED);

    // Seen by the service: green again. A bug still outranks it.
    let all = SeenActions {
        covered: declared.iter().cloned().collect(),
        ..SeenActions::default()
    };
    let report = build(&all).require(&required);
    assert_eq!(report.exit_code(), crate::exit::EXIT_OK);
    assert!(report.missing_required.is_empty());
    let mut bug = build(&seen).require(&required);
    bug.bugs_found = 1;
    assert_eq!(bug.exit_code(), crate::exit::EXIT_FAIL);

    // Nothing passed: the environment is to blame, not the action.
    let mut none = build(&seen).require(&required);
    none.passed_runs = 0;
    assert_eq!(none.exit_code(), crate::exit::EXIT_INCONCLUSIVE);
}

#[test]
fn a_required_name_the_model_lacks_or_nothing_can_see_is_refused() {
    let declared: Vec<String> = ["Approve", "FailAndReverse", "OpenAndDebit", "Refund"]
        .map(String::from)
        .to_vec();
    let map = wallet_action_map();
    let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();

    let ok = check_required(&names(&["Refund", "Refund", "Approve"]), &declared, &map).unwrap();
    assert_eq!(ok, names(&["Refund", "Approve"]));

    let err = check_required(&names(&["Refnd"]), &declared, &map).unwrap_err();
    let err = format!("{err:#}");
    assert!(
        err.contains("'Refnd' is not an action of the model"),
        "{err}"
    );
    assert!(err.contains("Approve, FailAndReverse"), "{err}");

    // In the model, but not in the map: no run could see it.
    let partial = ActionMap::parse_str(&wallet_map_yaml().replace(
        "  Refund:\n    POST: wallet/tx/refund\n    body: { tx: \"{{param.0}}\" }\n    expect: 200\n",
        "",
    ))
    .unwrap();
    let err = check_required(&names(&["Refund"]), &declared, &partial).unwrap_err();
    assert!(
        format!("{err:#}").contains("not in the action map"),
        "{err:#}"
    );
}

#[test]
fn a_swarm_walk_is_the_same_for_the_same_seed_and_turns_actions_off() {
    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let map = wallet_action_map();
    let formal = build_probe_formal_spec(&wallet_tla, None, &map).unwrap();
    let roots = vec![wallet_tla.parent().unwrap().to_path_buf()];
    let walks = |seed: u64, swarm: bool, keep_on: &[&str]| {
        let driver = ModelDriver::spawn_swarm(
            formal.clone(),
            FormalDefaults::default(),
            roots.clone(),
            &map,
            seed,
            swarm,
        )
        .unwrap();
        let keep: BTreeSet<String> = keep_on.iter().map(|s| s.to_string()).collect();
        (0..24)
            .map(|_| {
                let trace = driver
                    .generate_trace_keeping(6, 0.0, &BTreeSet::new(), &keep)
                    .unwrap();
                called_actions(&trace)
            })
            .collect::<Vec<_>>()
    };

    let all = ["Approve", "FailAndReverse", "OpenAndDebit", "Refund"];
    let a = walks(7, true, &[]);
    assert_eq!(a, walks(7, true, &[]), "the same seed, the same walks");
    assert_ne!(a, walks(8, true, &[]));
    assert_ne!(a, walks(7, false, &[]), "the swarm changes the walks");
    // Some walk leaves out an action that another one makes.
    let distinct = |walk: &Vec<String>| walk.iter().collect::<BTreeSet<_>>().len();
    assert!(a.iter().any(|walk| distinct(walk) < 4), "{a:?}");
    // With nothing to turn off, it is the plain walk: the swarm draws apart from the walk.
    assert_eq!(walks(7, true, &all), walks(7, false, &[]));
}

fn no_answers(cause: Cause, walks: usize) -> Vec<UnansweredWalks> {
    let mut unanswered = Vec::new();
    for _ in 0..walks {
        let why = format!("no {} answer", cause.as_str());
        unanswered::count(&mut unanswered, cause, why, None);
    }
    unanswered
}

#[test]
fn walks_without_an_answer_are_not_green_unless_the_caller_accepts_them() {
    let declared = vec!["OpenAndDebit".to_string()];
    let seen = SeenActions {
        covered: declared.iter().cloned().collect(),
        ..SeenActions::default()
    };
    let build = |walks: usize, unanswered: Vec<UnansweredWalks>, allow: &str| {
        let passed = walks - unanswered.iter().map(|u| u.walks).sum::<usize>();
        let mut report = build_explore_report(
            "W.tla".to_string(),
            1,
            walks,
            3,
            &declared,
            &wallet_action_map(),
            &seen,
            passed,
            unanswered,
            0,
            Duration::from_millis(1),
            Vec::new(),
            PathBuf::new(),
        );
        report.allow_unanswered = allow.parse().unwrap();
        report
    };
    use crate::exit::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_NOT_OBSERVED, EXIT_OK};
    let limit = |n| no_answers(Cause::Limit, n);
    for (walks, unanswered, allow, exit) in [
        (25, limit(0), "0", EXIT_OK),
        (25, limit(13), "0", EXIT_INCONCLUSIVE),
        (60, limit(1), "0", EXIT_INCONCLUSIVE),
        (60, limit(1), "1", EXIT_OK),
        (60, limit(2), "1", EXIT_INCONCLUSIVE),
        (60, limit(3), "5%", EXIT_OK),
        (60, limit(4), "5%", EXIT_INCONCLUSIVE),
        // Accepting all of them is not a pass when none passed.
        (3, limit(3), "100%", EXIT_INCONCLUSIVE),
        // The service broke: that is never accepted.
        (60, no_answers(Cause::Product, 1), "50%", EXIT_INCONCLUSIVE),
    ] {
        let label = format!("{walks} walks, {unanswered:?}, {allow}");
        assert_eq!(build(walks, unanswered, allow).exit_code(), exit, "{label}");
    }

    let mut both = limit(13);
    both.extend(no_answers(Cause::Environment, 2));
    let mut report = build(25, both, "0");
    let json: Value = serde_json::from_str(&serialize_redacted_json(&report).unwrap()).unwrap();
    assert_eq!(json["status"], "inconclusive");
    assert_eq!(json["inconclusive_runs"], 15);
    assert_eq!(json["unanswered"][0]["cause"], "limit");
    assert_eq!(json["unanswered"][0]["walks"], 13);
    assert!(
        json["unanswered"][0]["next"]
            .as_str()
            .unwrap()
            .contains("formal.limit")
    );
    assert_eq!(json["unanswered"][1]["cause"], "environment");
    let md = report.render_markdown();
    assert!(md.contains("15 of 25 walks gave no answer"), "{md}");
    assert!(md.contains("| 13 | limit | no limit answer |"), "{md}");

    // It outranks a required action that was not seen, which may be in one of those walks. A bug
    // outranks both.
    let required = ["Refund".to_string()];
    let report_4 = build(25, limit(0), "0").require(&required);
    assert_eq!(report_4.exit_code(), EXIT_NOT_OBSERVED);
    let report_2 = build(25, limit(1), "0").require(&required);
    assert_eq!(report_2.exit_code(), EXIT_INCONCLUSIVE);
    report.bugs_found = 1;
    assert_eq!(report.exit_code(), EXIT_FAIL);

    // What was accepted is still said.
    let accepted = build(60, limit(1), "5%");
    let md = accepted.render_markdown();
    assert!(
        md.contains("1 of 60 walks gave no answer, accepted by --allow-unanswered 5%"),
        "{md}"
    );
    let json: Value = serde_json::from_str(&serialize_redacted_json(&accepted).unwrap()).unwrap();
    assert_eq!(json["status"], "pass");
    assert_eq!(json["allow_unanswered"], "5%");

    // A refusal that was passed over is said, and one that no walk asked for is not green.
    let mut passed_over = build(60, limit(0), "0");
    passed_over.forbidden_skipped = vec![SkippedForbidden {
        action: "Refund".to_string(),
        times: 4,
        reason: "why".to_string(),
        never_asked: false,
    }];
    assert_eq!(passed_over.exit_code(), EXIT_OK);
    let md = passed_over.render_markdown();
    assert!(md.contains("| `Refund` | 4 | yes | why |"), "{md}");
    passed_over.forbidden_skipped[0].never_asked = true;
    assert_eq!(passed_over.exit_code(), EXIT_INCONCLUSIVE);
    let md = passed_over.render_markdown();
    assert!(
        md.contains("never asked for where the model forbids it: Refund"),
        "{md}"
    );

    for bad in ["", "-1", "1.5", "101%", "-1%", "-0%", "NaN%", "%", "few"] {
        assert!(bad.parse::<AllowUnanswered>().is_err(), "{bad}");
    }
}

/// A service that ticks by itself, and a call that is right only after `{from}` ticks.
const TICKING_TLA: &str = r#"---- MODULE Ticking ----
EXTENDS Integers
VARIABLES c, done
Init == c = 0 /\ done = FALSE
Tick == c < 270 /\ c' = c + 1 /\ UNCHANGED done
Finish == c >= {from} /\ ~done /\ done' = TRUE /\ UNCHANGED c
Again == done /\ done' = FALSE /\ UNCHANGED c
Spec == Init /\ [][Tick \/ Finish \/ Again]_<<c, done>>
====
"#;

#[test]
fn a_call_that_could_not_be_judged_is_looked_at_again_before_it_is_a_bug() {
    let map = r#"
requires: { services: [svc] }
formal:
  probes: { state: { type: http, service: svc, method: GET, path: /state } }
  observe_defaults: { probes: [state], state: { done: { from: probe.state.done } } }
  initial: {}
calls:
  Finish: { POST: svc/finish, expect: 200 }
  Again: { POST: svc/again, expect: 200 }
internal: [Tick]
"#;
    let map = ActionMap::parse_str(map).unwrap();
    // It is right after 260 ticks, more than are looked at while walking; or never.
    for (from, forbidden) in [("260", false), ("999", true)] {
        let dir = tempfile::tempdir().unwrap();
        let tla = dir.path().join("Ticking.tla");
        std::fs::write(&tla, TICKING_TLA.replace("{from}", from)).unwrap();
        std::fs::write(tla.with_extension("cfg"), "SPECIFICATION Spec\n").unwrap();
        let roots = vec![dir.path().to_path_buf()];
        let formal = build_probe_formal_spec(&tla, None, &map).unwrap();
        let driver =
            ModelDriver::spawn(formal, FormalDefaults::default(), roots.clone(), &map, 3).unwrap();
        let mut walks = (0..40).map(|_| driver.generate_trace(3, 0.0, &BTreeSet::new()).unwrap());
        let is_finish = |t: &CandidateTrace| {
            let last = t.events.last();
            t.ends_unproven()
                && matches!(last, Some(CandidateEvent::Forbidden { transition, .. }) if transition.action == "Finish")
        };
        let trace = walks
            .find(is_finish)
            .expect("the call is made all the same");
        let again = driver.reground_thoroughly(trace.init_index, trace.event_plans());
        let proven = again.unwrap().is_some_and(|t| !t.ends_unproven());
        assert_eq!(proven, forbidden, "from {from}");

        // The checker sees the call, and the service may be right with a 200.
        let compiled = compile_candidate_trace(&trace, &map, "x", "t", None, &roots).unwrap();
        let Some(Step::Http(http)) = compiled.spec.steps.last() else {
            panic!("not a request");
        };
        assert!(http.expect.status.accepts(200) && http.expect.status.accepts(409));
        assert_eq!(http.observe.as_ref().unwrap().burst.len(), 1);
        assert_eq!(compiled.spec.formal.unwrap().hidden, Some(64));
    }
}

/// A failing prefix that is made again may lose its silent tail, and the next prefix is cut from
/// what ran, not from what was asked.
#[test]
fn a_prefix_that_ran_shorter_than_asked_does_not_break_the_search() {
    let plan = |n: usize| -> Vec<EventPlan> {
        (0..n)
            .map(|act_idx| EventPlan::Sequential { act_idx })
            .collect()
    };
    let mut asked = Vec::new();
    shorten_tail(plan(20), |prefix| {
        asked.push(prefix.len());
        Ok(match prefix.len() {
            // Of ten or more, only the first four did something.
            10.. => Tried::Failed(plan(4)),
            n if n >= 4 => Tried::Failed(prefix),
            _ => Tried::Passed,
        })
    })
    .unwrap();
    assert_eq!(asked, [10, 2, 3]);
}
