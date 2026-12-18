use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::config::{FormalDefaults, ProjectConfig};
use crate::lifecycle::Workbench;
use crate::spec::{FormalMode, Step};
use crate::synthesize::{ActionMap, build_probe_formal_spec};

use super::report::build_explore_report;
use super::shrink::FailureKind;
use super::*;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn wallet_action_map() -> ActionMap {
    ActionMap::parse_str(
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
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
            debits:
              "{{param.0}}":
                from: "probe.wallet_state.debits.{{param.0}}"
                as: int
              "...": 0
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/approve
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
  FailAndReverse:
    steps:
      - type: http
        name: "fail-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/fail
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
  Refund:
    steps:
      - type: http
        name: "refund-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/refund
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
            refunds:
              "{{param.0}}":
                from: "probe.wallet_state.refunds.{{param.0}}"
                as: int
              "...": 0
"#,
    )
    .unwrap()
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
        for act in trace.executed_action_names() {
            covered.insert(act);
        }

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
    let covered: BTreeSet<String> = declared.iter().cloned().collect();

    // Clean pass -> exit 0
    let pass_report = build_explore_report(
        "WalletLedger.tla".to_string(),
        42,
        12,
        19,
        &declared,
        &covered,
        12,
        0,
        Duration::from_millis(840),
        Vec::new(),
        tmp.path().to_path_buf(),
    );
    assert_eq!(pass_report.exit_code(), crate::cli::EXIT_OK);
    assert_eq!(pass_report.coverage_pct, 100.0);
    assert!(pass_report.uncovered_actions.is_empty());

    // Bug found -> exit 1
    let bug_report = build_explore_report(
            "WalletLedger.tla".to_string(),
            7,
            4,
            11,
            &declared,
            &covered,
            3,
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
    assert_eq!(bug_report.exit_code(), crate::cli::EXIT_FAIL);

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

    // All inconclusive -> exit 2
    let inc_report = build_explore_report(
        "WalletLedger.tla".to_string(),
        42,
        3,
        0,
        &declared,
        &BTreeSet::new(),
        0,
        3,
        Duration::from_millis(50),
        Vec::new(),
        tmp.path().to_path_buf(),
    );
    assert_eq!(inc_report.exit_code(), crate::cli::EXIT_INCONCLUSIVE);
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
        for act in tr.executed_action_names() {
            covered.insert(act);
        }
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
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}"
        service: wallet
        method: POST
        path: /tx/open
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available: { from: probe.wallet_state.available, as: int }
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}"
        service: wallet
        method: POST
        path: /tx/approve
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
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
