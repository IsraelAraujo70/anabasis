use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config::FormalDefaults;
use crate::spec::{ReproductionSpec, StatusExpect, Step, deep_merge_state_value};

use super::action_map::render_yaml_string;
use super::*;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn wallet_action_map_yaml() -> &'static str {
    r#"
id_prefix: wallet-synth
source: examples/python-wallet/WalletLedger.tla
requires:
  services: [wallet]
formal:
  spec: WalletLedger.tla
  cfg: WalletLedger.cfg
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
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
            - path: "status.{{param.0}}"
              equals: "{{state.status.{{param.0}}}}"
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
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/approve
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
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
        name: "fail-{{param.0}}-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/fail
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
  Refund:
    steps:
      - type: http
        name: "refund-{{param.0}}-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/refund
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
            - path: "refunds.{{param.0}}"
              equals: "{{state.refunds.{{param.0}}}}"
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
"#
}

#[test]
fn action_mode_synthesizes_valid_yaml_for_wallet_refund() {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("action_map.yaml");
    let out_path = tmp.path().join("refund.yaml");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let defaults = FormalDefaults::default();
    let report = synthesize(&SynthesizeOptions {
        spec: Some(&wallet_tla),
        cfg: None,
        map: &map_path,
        out: Some(&out_path),
        mode: SynthesizeMode::Action,
        target_action: Some("Refund"),
        suite: None,
        max_states: DEFAULT_SYNTH_MAX_STATES,
        max_depth: DEFAULT_SYNTH_MAX_DEPTH,
        concurrent: false,
        formal_defaults: &defaults,
        search_roots: &[],
    })
    .unwrap();

    assert_eq!(report.status, SynthesizeStatus::Synthesized);
    assert_eq!(report.specs.len(), 1);
    assert_eq!(
        report.specs[0].actions,
        vec!["OpenAndDebit", "Approve", "Refund"]
    );
    assert_eq!(report.specs[0].steps, 3);
    assert!(out_path.is_file());

    let yaml = std::fs::read_to_string(&out_path).unwrap();
    let parsed = ReproductionSpec::parse_str(&yaml).unwrap();
    assert_eq!(parsed.id, "wallet-synth-refund");
    assert_eq!(parsed.steps.len(), 3);
    assert!(parsed.formal.is_some());

    // Verify typed numeric interpolation (`available: 9`, `refunds.<tx>: 1`) on Refund step.
    let Step::Http(refund_step) = &parsed.steps[2] else {
        panic!("expected HttpStep for Refund");
    };
    assert_eq!(refund_step.expect.body[0].equals, Some(json!(9)));
    assert_eq!(refund_step.expect.body[1].equals, Some(json!(1)));
    assert_eq!(
        refund_step
            .observe
            .as_ref()
            .and_then(|o| o.action.as_deref()),
        Some("Refund")
    );
}

#[test]
fn counterexample_mode_finds_overdraft_violation_and_synthesizes_repro() {
    let tmp = tempfile::tempdir().unwrap();
    let tla_path = tmp.path().join("BuggyWallet.tla");
    let cfg_path = tmp.path().join("finding-overdraft.cfg");
    let map_path = tmp.path().join("map.yaml");
    let out_path = tmp.path().join("overdraft-repro.yaml");

    // Buggy spec: Debit does NOT check `available >= 4`, allowing overdraft!
    std::fs::write(
        &tla_path,
        r#"---- MODULE BuggyWallet ----
EXTENDS Integers
CONSTANTS Txs
VARIABLES available, debits
vars == <<available, debits>>
Init ==
    /\ available = 5
    /\ debits = [t \in Txs |-> 0]
Debit(t) ==
    /\ debits[t] = 0
    /\ available' = available - 4
    /\ debits' = [debits EXCEPT ![t] = 1]
Next == \E t \in Txs : Debit(t)
Spec == Init /\ [][Next]_vars
AvailableNeverNegative == available >= 0
====
"#,
    )
    .unwrap();
    std::fs::write(
        &cfg_path,
        "SPECIFICATION Spec\nCONSTANTS\n  Txs = {t1, t2}\nINVARIANT AvailableNeverNegative\n",
    )
    .unwrap();
    std::fs::write(
        &map_path,
        r#"id_prefix: finding
requires:
  services: [wallet]
actions:
  Debit:
    steps:
      - type: http
        name: "debit-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/debit
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
"#,
    )
    .unwrap();

    let defaults = FormalDefaults::default();
    let report = synthesize(&SynthesizeOptions {
        spec: Some(&tla_path),
        cfg: Some(&cfg_path),
        map: &map_path,
        out: Some(&out_path),
        mode: SynthesizeMode::Counterexample,
        target_action: None,
        suite: None,
        max_states: DEFAULT_SYNTH_MAX_STATES,
        max_depth: DEFAULT_SYNTH_MAX_DEPTH,
        concurrent: false,
        formal_defaults: &defaults,
        search_roots: &[],
    })
    .unwrap();

    assert_eq!(report.status, SynthesizeStatus::Synthesized);
    assert_eq!(report.violation.as_deref(), Some("invariant"));
    assert_eq!(report.invariant.as_deref(), Some("AvailableNeverNegative"));
    assert_eq!(report.specs.len(), 1);
    assert_eq!(report.specs[0].actions, vec!["Debit", "Debit"]);

    let yaml = std::fs::read_to_string(&out_path).unwrap();
    let parsed = ReproductionSpec::parse_str(&yaml).unwrap();
    assert_eq!(parsed.steps.len(), 2);
    let Step::Http(second) = &parsed.steps[1] else {
        panic!("expected HttpStep");
    };
    assert_eq!(second.expect.body[0].equals, Some(json!(-3)));
    assert!(parsed.formal.is_some());
}

#[test]
fn counterexample_mode_reports_no_counterexample_on_safe_model() {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("action_map.yaml");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let defaults = FormalDefaults::default();
    let report = synthesize(&SynthesizeOptions {
        spec: Some(&wallet_tla),
        cfg: None,
        map: &map_path,
        out: None,
        mode: SynthesizeMode::Counterexample,
        target_action: None,
        suite: None,
        max_states: DEFAULT_SYNTH_MAX_STATES,
        max_depth: DEFAULT_SYNTH_MAX_DEPTH,
        concurrent: false,
        formal_defaults: &defaults,
        search_roots: &[],
    })
    .unwrap();

    assert_eq!(report.status, SynthesizeStatus::NoCounterexample);
    assert!(report.specs.is_empty());
    assert!(!report.budget_exceeded);
}

#[test]
fn concurrency_groups_consecutive_same_action_http_steps() {
    let tmp = tempfile::tempdir().unwrap();
    let tla_path = tmp.path().join("RaceWallet.tla");
    let cfg_path = tmp.path().join("RaceWallet.cfg");
    let map_path = tmp.path().join("map.yaml");
    let out_path = tmp.path().join("race.yaml");

    std::fs::write(
        &tla_path,
        r#"---- MODULE RaceWallet ----
EXTENDS Integers
CONSTANTS Txs
VARIABLES available, debits
vars == <<available, debits>>
Init ==
    /\ available = 5
    /\ debits = [t \in Txs |-> 0]
OpenAndDebit(t) ==
    /\ debits[t] = 0
    /\ available' = available - 4
    /\ debits' = [debits EXCEPT ![t] = 1]
Next == \E t \in Txs : OpenAndDebit(t)
Spec == Init /\ [][Next]_vars
AvailableNeverNegative == available >= 0
====
"#,
    )
    .unwrap();
    std::fs::write(
        &cfg_path,
        "SPECIFICATION Spec\nCONSTANTS\n  Txs = {t1, t2}\nINVARIANT AvailableNeverNegative\n",
    )
    .unwrap();
    std::fs::write(
        &map_path,
        r#"id_prefix: race
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
concurrency:
  enabled: true
  same_action_groups: [OpenAndDebit]
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: OpenAndDebit
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            debits:
              "{{param.0}}":
                from: "probe.wallet_state.debits.{{param.0}}"
                as: int
              "...": 0
"#,
    )
    .unwrap();

    let defaults = FormalDefaults::default();
    let options = SynthesizeOptions {
        spec: Some(&tla_path),
        cfg: Some(&cfg_path),
        map: &map_path,
        out: Some(&out_path),
        mode: SynthesizeMode::Counterexample,
        target_action: None,
        suite: None,
        max_states: DEFAULT_SYNTH_MAX_STATES,
        max_depth: DEFAULT_SYNTH_MAX_DEPTH,
        concurrent: false,
        formal_defaults: &defaults,
        search_roots: &[],
    };
    let report = synthesize(&options).unwrap();

    assert_eq!(report.status, SynthesizeStatus::Synthesized);
    assert_eq!(report.specs[0].steps, 1);
    assert_eq!(report.specs[0].concurrent_groups, 1);

    let yaml = std::fs::read_to_string(&out_path).unwrap();
    let parsed = ReproductionSpec::parse_str(&yaml).unwrap();
    assert_eq!(parsed.steps.len(), 1);
    let Step::HttpConcurrent(conc) = &parsed.steps[0] else {
        panic!("expected HttpConcurrent step, got {:?}", parsed.steps[0]);
    };
    assert_eq!(conc.requests.len(), 2);
    assert_eq!(conc.expect.status, StatusExpect::Single(200));
    assert_eq!(conc.expect.counts.get(&200), Some(&2));
    let obs = conc.observe.as_ref().expect("merged observe preserved");
    assert!(obs.action.is_none() && obs.params.is_none());
    let burst: Vec<_> = obs
        .burst
        .iter()
        .flatten()
        .map(|b| (&*b.action, &b.params))
        .collect();
    let (t1, t2) = (
        Some(serde_json::json!(["t1"])),
        Some(serde_json::json!(["t2"])),
    );
    assert_eq!(burst, [("OpenAndDebit", &t1), ("OpenAndDebit", &t2)]);
    assert_eq!(obs.probes, vec!["wallet_state"]);
    let debits_obj = obs.state["debits"].as_object().unwrap();
    assert!(debits_obj.contains_key("t1"));
    assert!(debits_obj.contains_key("t2"));
    assert!(debits_obj.contains_key(everystate::conform::REST_KEY));
    assert!(!yaml.contains("hidden_actions"), "{yaml}");

    // A template that observes only the action is enough for a burst.
    let map = std::fs::read_to_string(&map_path).unwrap();
    let (bare, _) = map.split_once("          probes: [wallet_state]").unwrap();
    std::fs::write(&map_path, bare).unwrap();
    synthesize(&options).unwrap();
}

#[test]
fn suite_uncovered_mode_generates_yaml_from_suite_json_and_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("action_map.yaml");
    let suite_path = tmp.path().join("suite.json");
    let out_dir = tmp.path().join("generated");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let suite_json = json!({
        "formal_coverage": [
            {
                "spec": "WalletLedger.tla",
                "spec_path": display_path(&wallet_tla),
                "uncovered_actions": [
                    {
                        "action": "Refund",
                        "status": "found",
                        "unreachable_within_budget": false,
                        "witness": [
                            {
                                "state": {
                                    "available": 10,
                                    "status": {"t1": "NONE", "t2": "NONE"},
                                    "debits": {"t1": 0, "t2": 0},
                                    "refunds": {"t1": 0, "t2": 0}
                                }
                            },
                            {
                                "action": "OpenAndDebit",
                                "action_label": "OpenAndDebit(t1)",
                                "state": {
                                    "available": 6,
                                    "status": {"t1": "PROCESSING", "t2": "NONE"},
                                    "debits": {"t1": 1, "t2": 0},
                                    "refunds": {"t1": 0, "t2": 0}
                                }
                            },
                            {
                                "action": "Approve",
                                "action_label": "Approve(t1)",
                                "state": {
                                    "available": 6,
                                    "status": {"t1": "APPROVED", "t2": "NONE"},
                                    "debits": {"t1": 1, "t2": 0},
                                    "refunds": {"t1": 0, "t2": 0}
                                }
                            },
                            {
                                "action": "Refund",
                                "action_label": "Refund(t1)",
                                "state": {
                                    "available": 9,
                                    "status": {"t1": "REFUNDED", "t2": "NONE"},
                                    "debits": {"t1": 1, "t2": 0},
                                    "refunds": {"t1": 1, "t2": 0}
                                }
                            }
                        ]
                    },
                    {
                        "action": "FailAndReverse",
                        "status": "found",
                        "witness": null
                    }
                ]
            }
        ]
    });
    std::fs::write(
        &suite_path,
        serde_json::to_string_pretty(&suite_json).unwrap(),
    )
    .unwrap();

    let defaults = FormalDefaults::default();
    let report = synthesize(&SynthesizeOptions {
        spec: None,
        cfg: None,
        map: &map_path,
        out: Some(&out_dir),
        mode: SynthesizeMode::SuiteUncovered,
        target_action: None,
        suite: Some(&suite_path),
        max_states: DEFAULT_SYNTH_MAX_STATES,
        max_depth: DEFAULT_SYNTH_MAX_DEPTH,
        concurrent: false,
        formal_defaults: &defaults,
        search_roots: &[],
    })
    .unwrap();

    assert_eq!(report.status, SynthesizeStatus::Synthesized);
    assert_eq!(report.specs.len(), 2);

    let refund_file = out_dir.join("wallet-synth-refund.yaml");
    let fail_file = out_dir.join("wallet-synth-failandreverse.yaml");
    assert!(refund_file.is_file());
    assert!(fail_file.is_file());

    let parsed_refund =
        ReproductionSpec::parse_str(&std::fs::read_to_string(&refund_file).unwrap()).unwrap();
    assert_eq!(parsed_refund.steps.len(), 3);
    let parsed_fail =
        ReproductionSpec::parse_str(&std::fs::read_to_string(&fail_file).unwrap()).unwrap();
    assert_eq!(parsed_fail.steps.len(), 2);
}

#[test]
fn parse_action_label_handles_strings_numbers_bools_and_nested_exprs() {
    assert_eq!(parse_action_label_params("Tick"), Vec::<Value>::new());
    assert_eq!(
        parse_action_label_params("OpenAndDebit(t1)"),
        vec![json!("t1")]
    );
    assert_eq!(
        parse_action_label_params(r#"Transfer("a, b", 42, TRUE, <<1, 2>>)"#),
        vec![json!("a, b"), json!(42), json!(true), json!("<<1, 2>>")]
    );
}

#[test]
fn preserves_runtime_variables_and_rejects_unknown_action_map_fields() {
    let bad_yaml = r#"
id_prefix: x
unknown_field: 123
actions:
  A:
    steps: []
"#;
    assert!(ActionMap::parse_str(bad_yaml).is_err());

    let tr = TraceTransition {
        action: "Open".to_string(),
        action_label: Some("Open(t1)".to_string()),
        params: vec![json!("t1")],
        named_params: BTreeMap::from([("t".to_string(), json!("t1"))]),
        prev_state: BTreeMap::new(),
        state: BTreeMap::from([("available".to_string(), json!(6))]),
    };
    let rendered = render_yaml_string("/tx/{{param.0}}/{{runtime_id}}", 1, &tr, false).unwrap();
    assert_eq!(rendered.as_str(), Some("/tx/t1/{{runtime_id}}"));

    let named = render_yaml_string("{{param.t}}", 1, &tr, true).unwrap();
    assert_eq!(named.as_str(), Some("t1"));

    assert!(render_yaml_string("{{param.5}}", 1, &tr, true).is_err());
    assert!(render_yaml_string("{{state.nope}}", 1, &tr, true).is_err());
}

#[test]
fn cli_parses_all_synthesize_flags() {
    use clap::Parser;
    let cli = crate::cli::Cli::try_parse_from([
        "anabasis",
        "synthesize",
        "--spec",
        "WalletLedger.tla",
        "--cfg",
        "finding.cfg",
        "--map",
        "action_map.yaml",
        "--out",
        "out.yaml",
        "--mode",
        "action",
        "--target-action",
        "Refund",
        "--suite",
        "suite.json",
        "--max-states",
        "1000",
        "--max-depth",
        "12",
        "--concurrent",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        crate::cli::Command::Synthesize {
            mode: Some(SynthesizeMode::Action),
            max_states: 1000,
            max_depth: 12,
            concurrent: true,
            ..
        }
    ));
}

#[test]
fn deep_merge_replaces_projection_descriptors_instead_of_blending() {
    let mut a = json!({"from": "probe.a.x", "default": "NONE"});
    let b = json!({"from": "probe.b.y", "omit_if_null": true});
    deep_merge_state_value(&mut a, &b);
    assert_eq!(a, b);
}

#[test]
fn suite_uncovered_skips_unmapped_action_witness_and_synthesizes_mappable_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let suite_json_path = root.join("suite.json");
    std::fs::write(
            &suite_json_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "formal_coverage": [
                    {
                        "spec": "WalletLedger.tla",
                        "uncovered_actions": [
                            {
                                "action": "Refund",
                                "witness": [
                                    { "action": null, "action_label": null, "state": { "available": 10 } },
                                    { "action": "OpenAndDebit", "action_label": "OpenAndDebit(\"t1\")", "state": { "available": 6 } },
                                    { "action": "ProviderSettle", "action_label": "ProviderSettle(\"t1\")", "state": { "available": 6 } },
                                    { "action": "Refund", "action_label": "Refund(\"t1\")", "state": { "available": 10 } }
                                ]
                            },
                            {
                                "action": "OpenAndDebit",
                                "witness": [
                                    { "action": null, "action_label": null, "state": { "available": 10 } },
                                    { "action": "OpenAndDebit", "action_label": "OpenAndDebit(\"t1\")", "state": { "available": 6 } }
                                ]
                            }
                        ]
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

    let map_path = root.join("action_map.yaml");
    std::fs::write(
        &map_path,
        r#"
id_prefix: synth
formal:
  spec: WalletLedger.tla
actions:
  OpenAndDebit:
    steps:
      - type: http
        service: api
        method: POST
        path: "/tx/{{param.0}}/debit"
        expect:
          status: 200
  Refund:
    steps:
      - type: http
        service: api
        method: POST
        path: "/tx/{{param.0}}/refund"
        expect:
          status: 200
"#,
    )
    .unwrap();

    let out_dir = root.join("synthesized");
    let report = synthesize(&SynthesizeOptions {
        spec: None,
        cfg: None,
        map: &map_path,
        out: Some(&out_dir),
        mode: SynthesizeMode::SuiteUncovered,
        target_action: None,
        suite: Some(&suite_json_path),
        max_states: DEFAULT_SYNTH_MAX_STATES,
        max_depth: DEFAULT_SYNTH_MAX_DEPTH,
        concurrent: false,
        formal_defaults: &FormalDefaults::default(),
        search_roots: &[root.to_path_buf()],
    })
    .unwrap();

    assert_eq!(report.status, SynthesizeStatus::Synthesized);
    assert_eq!(report.specs.len(), 1, "{report:?}");
    assert_eq!(report.specs[0].target, "OpenAndDebit");
    assert!(report.specs[0].out_file.as_ref().unwrap().is_file());

    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert_eq!(report.skipped[0].action, "Refund");
    assert!(
        report.skipped[0]
            .reason
            .contains("unmapped action 'ProviderSettle' in witness"),
        "unexpected skip reason: {}",
        report.skipped[0].reason
    );
}

/// To the checker `Next` is one action here; it still knows which operator took
/// the step, and with which arguments.
#[test]
fn a_step_inside_a_bulleted_next_keeps_its_name_and_params() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Held.tla"),
        "---- MODULE Held ----\nEXTENDS Naturals\nVARIABLE n\nInit == n = 0\nAdd(i) == n' = n + i\nNext == /\\ \\E i \\in {1, 2} : Add(i)\nSpec == Init /\\ [][Next]_n\n====\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("Held.cfg"), "SPECIFICATION Spec\n").unwrap();
    let spec: crate::spec::FormalSpec = serde_yaml::from_str("spec: Held.tla").unwrap();
    let roots = [dir.path().to_path_buf()];
    let steps = std::thread::spawn(move || {
        everystate::arena::run(|| {
            let loaded = crate::formal::load_model(&spec, &FormalDefaults::default(), &roots)
                .unwrap_or_else(|e| panic!("{e}"));
            let step = |act| {
                let t = super::trace::transition_from_action(act, BTreeMap::new(), BTreeMap::new());
                (t.action, t.action_label.unwrap(), t.params)
            };
            loaded.model.actions.iter().map(step).collect::<Vec<_>>()
        })
    })
    .join()
    .unwrap();
    assert_eq!(
        steps,
        [
            ("Add".to_string(), "Add(1)".to_string(), vec![json!(1)]),
            ("Add".to_string(), "Add(2)".to_string(), vec![json!(2)]),
        ]
    );
}
