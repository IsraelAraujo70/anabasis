use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config::FormalDefaults;
use crate::spec::{ReproductionSpec, StatusExpect, Step, deep_merge_state_value};

use super::placeholders::{parse_action_label_params, render_yaml_string};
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
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect:
      status: 200
      body:
        - { path: available, equals: "{{state.available}}" }
        - { path: "status.{{param.0}}", equals: "{{state.status.{{param.0}}}}" }
  Approve:
    POST: wallet/tx/approve
    body: { tx: "{{param.0}}" }
    expect:
      status: 200
      body:
        - { path: available, equals: "{{state.available}}" }
  FailAndReverse:
    POST: wallet/tx/fail
    body: { tx: "{{param.0}}" }
    expect: 200
  Refund:
    POST: wallet/tx/refund
    body: { tx: "{{param.0}}" }
    expect:
      status: 200
      body:
        - { path: available, equals: "{{state.available}}" }
        - { path: "refunds.{{param.0}}", equals: "{{state.refunds.{{param.0}}}}" }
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
formal:
  probes:
    st: { type: http, service: wallet, method: GET, path: /state }
  initial: { probes: [st], state: { available: { from: probe.st.available, as: int } } }
calls:
  Debit:
    POST: wallet/tx/debit
    body: { tx: "{{param.0}}" }
    expect:
      status: 200
      body:
        - { path: available, equals: "{{state.available}}" }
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
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect: 200
    observe:
      probes: [wallet_state]
      state:
        available: { from: probe.wallet_state.available, as: int }
        debits:
          "{{param.0}}": { from: "probe.wallet_state.debits.{{param.0}}", as: int }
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

    // A call that says nothing about its observation is enough for a burst.
    let map = std::fs::read_to_string(&map_path).unwrap();
    let (bare, _) = map.split_once("    observe:").unwrap();
    let initial = "  initial: { probes: [wallet_state], state: { available: { from: probe.wallet_state.available } } }\nconcurrency:";
    std::fs::write(&map_path, bare.replacen("concurrency:", initial, 1)).unwrap();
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
calls:
  A: { GET: api/a, expect: 200 }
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
  probes:
    st: { type: http, service: api, method: GET, path: /state }
  initial: { probes: [st], state: { available: { from: probe.st.available } } }
calls:
  OpenAndDebit: { POST: "api/tx/{{param.0}}/debit", expect: 200 }
  Refund: { POST: "api/tx/{{param.0}}/refund", expect: 200 }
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

const APPROVE_WAIT: &str = r#"
  - Approve:
      GET: wallet/state
      expect: { status: 200, body: [{ path: "status.{{param.0}}", equals: APPROVED }] }
"#;

/// The wallet's map with `internal` and `simulated` as given, and the calls named in `calls`.
fn wallet_map(calls: &[&str], rest: &str) -> String {
    let head = wallet_action_map_yaml().split("calls:").next().unwrap();
    let paths = BTreeMap::from([
        ("OpenAndDebit", "open"),
        ("Approve", "approve"),
        ("FailAndReverse", "fail"),
        ("Refund", "refund"),
    ]);
    let call = |name: &&str| {
        let path = paths[name];
        format!(
            "  {name}: {{ POST: wallet/tx/{path}, body: {{ tx: \"{{{{param.0}}}}\" }}, expect: 200 }}\n"
        )
    };
    let calls: String = calls.iter().map(call).collect();
    format!("{head}calls:\n{calls}{rest}\n")
}

fn synthesize_refund(map: &str, target: &str) -> anyhow::Result<SynthesizeReport> {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("wallet.yaml");
    std::fs::write(&map_path, map).unwrap();
    synthesize(&SynthesizeOptions {
        spec: Some(&repo_root().join("examples/python-wallet/WalletLedger.tla")),
        cfg: None,
        map: &map_path,
        out: None,
        mode: SynthesizeMode::Action,
        target_action: Some(target),
        suite: None,
        max_states: DEFAULT_SYNTH_MAX_STATES,
        max_depth: DEFAULT_SYNTH_MAX_DEPTH,
        concurrent: false,
        formal_defaults: &FormalDefaults::default(),
        search_roots: &[],
    })
}

fn only_spec(report: &SynthesizeReport) -> ReproductionSpec {
    ReproductionSpec::parse_str(report.specs[0].yaml.as_ref().unwrap()).unwrap()
}

/// A read names an action only where what it reads can show it. Otherwise the request does, and its
/// answer is no promise of the effect.
#[test]
fn a_call_that_ends_in_a_wait_is_named_where_it_can_be_seen() {
    let wait = r#"
  Approve:
    steps:
      - { POST: wallet/tx/approve, body: { tx: "{{param.0}}" }, expect: 202 }
      - wait: { GET: wallet/state, expect: { status: 200, body: [{ path: "status.{{param.0}}", equals: APPROVED }] } }"#;
    let map = wallet_map(&["OpenAndDebit"], wait);
    let named = |map: &str| -> Vec<(String, bool)> {
        let spec = only_spec(&synthesize_refund(map, "Approve").unwrap());
        let observe = spec.steps[1..].iter().map(|s| s.observe());
        observe
            .map(|o| match o {
                Some(crate::spec::ObserveSpec {
                    action: Some(action),
                    ..
                }) => (action.clone(), true),
                Some(o) => {
                    let entry = o.burst[0].as_ref().unwrap();
                    assert!(entry.effect_optional && entry.params.is_some());
                    (entry.action.clone(), false)
                }
                None => ("none".to_string(), false),
            })
            .collect()
    };
    let of = |name: &str, by_action| (name.to_string(), by_action);
    // The balance, all that is read, is the same before and after an approval.
    assert_eq!(named(&map), [of("Approve", false), of("none", false)]);
    let balance = "        as: int\n";
    let status = "      status: { t1: { from: probe.wallet_state.status.t1 }, \"...\": 0 }\n";
    let seen = map.replacen(balance, &format!("{balance}{status}"), 1);
    assert_eq!(named(&seen), [of("none", false), of("Approve", true)]);
    // What the request may be answered with is kept.
    let mixed = map.replace("expect: 202", "expect: 422");
    let spec = only_spec(&synthesize_refund(&mixed, "Approve").unwrap());
    let entry = spec.steps[1].observe().unwrap().burst[0].clone().unwrap();
    assert_eq!((entry.effect_optional, entry.refused), (true, Some(vec![])));
}

#[test]
fn an_internal_action_is_never_a_request_and_is_the_only_one_that_may_go_unobserved() {
    let calls = ["OpenAndDebit", "Refund"];
    // Without a wait there is nothing to run for it, and the report says so.
    let map = wallet_map(&calls, "internal: [Approve]");
    let report = synthesize_refund(&map, "Refund").unwrap();
    assert_eq!(
        report.specs[0].actions,
        ["OpenAndDebit", "Approve", "Refund"]
    );
    assert_eq!(report.specs[0].not_driven, ["Approve"]);
    let spec = only_spec(&report);
    let formal = spec.formal.as_ref().unwrap();
    assert_eq!(formal.hidden_actions, ["Approve"]);
    assert_eq!(formal.hidden, Some(16));
    let actions: Vec<_> = spec
        .steps
        .iter()
        .map(|s| s.observe().unwrap().action.clone().unwrap())
        .collect();
    assert_eq!(actions, ["OpenAndDebit", "Refund"]);
    let err = synthesize_refund(&map, "Approve").unwrap_err().to_string();
    assert!(err.contains("give it a wait"), "{err}");

    // With one, the test waits for it, for each transaction.
    let report = synthesize_refund(
        &wallet_map(&calls, &format!("internal:{APPROVE_WAIT}")),
        "Refund",
    )
    .unwrap();
    assert!(report.specs[0].not_driven.is_empty());
    let spec = only_spec(&report);
    let Step::WaitUntil(wait) = &spec.steps[1] else {
        panic!("expected a wait, got {:?}", spec.steps[1]);
    };
    assert_eq!((wait.timeout_s, wait.interval_s), (30, 1));
    assert_eq!(
        wait.observe.as_ref().unwrap().action.as_deref(),
        Some("Approve")
    );
    let Step::Http(read) = &*wait.step else {
        panic!("expected a GET, got {:?}", wait.step);
    };
    assert_eq!(read.expect.body[0].path, "status.t1");
    assert_eq!(spec.formal.unwrap().hidden_actions, ["Approve"]);

    // What is missing is named, all of it.
    let err = synthesize_refund(&wallet_map(&["Refund"], ""), "Refund")
        .unwrap_err()
        .to_string();
    assert!(err.contains("[OpenAndDebit, Approve]"), "{err}");
    let typo = wallet_map(&calls, "internal: [Aprove]");
    let err = synthesize_refund(&typo, "Refund").unwrap_err().to_string();
    assert!(err.contains("'Aprove' is not an action"), "{err}");
}

#[test]
fn a_call_that_may_be_refused_is_judged_by_its_answer() {
    let entry = |expect: &str| {
        let map = wallet_map(&["OpenAndDebit"], "").replace("expect: 200", expect);
        let spec = only_spec(&synthesize_refund(&map, "OpenAndDebit").unwrap());
        let observe = spec.steps[0].observe().unwrap().clone();
        (observe.action, observe.burst.into_iter().next().flatten())
    };
    // A 409 means that it did not happen, though the map expects one too.
    let (action, burst) = entry("expect: [200, 409], refused: [409]");
    let burst = burst.unwrap();
    assert_eq!(
        (action, burst.happened(200), burst.happened(409)),
        (None, Some(true), Some(false))
    );
    // A success is all there can be, or the refusal is what the action is about.
    for expect in [
        "expect: 200",
        "expect: [200, 201]",
        "expect: 409",
        "expect: [400, 409]",
    ] {
        assert_eq!(
            entry(expect),
            (Some("OpenAndDebit".to_string()), None),
            "{expect}"
        );
    }
}

#[test]
fn a_simulated_action_is_observed_where_the_test_does_it() {
    let map = wallet_map(
        &["OpenAndDebit", "Refund"],
        r#"
simulated:
  Approve:
    steps:
      - sql_write: UPDATE tx SET status = 'APPROVED' WHERE id = '{{param.0}}'
      - sql: SELECT status FROM tx
        expect: [{ path: 0.status, equals: APPROVED }]
"#,
    );
    let spec = only_spec(&synthesize_refund(&map, "Refund").unwrap());
    let Step::SqlWrite(write) = &spec.steps[1] else {
        panic!("expected the write, got {:?}", spec.steps[1]);
    };
    // Nothing else may go unobserved, and the write is a setup step that names the action.
    assert_eq!(
        write.observe.as_ref().unwrap().action.as_deref(),
        Some("Approve")
    );
    assert_eq!(write.role, crate::spec::Role::Setup);
    assert!(spec.steps[2].observe().is_none());
    assert_eq!(spec.steps[1].actors(), [crate::spec::Actor::Test]);
    let formal = spec.formal.unwrap();
    assert!(formal.hidden_actions.is_empty() && formal.hidden.is_none());

    // It cannot become coverage, so no spec is written to cover it.
    let map = ActionMap::parse_str(&map).unwrap();
    assert!(
        map.cannot_exercise("Approve")
            .unwrap()
            .starts_with("simulated")
    );
    assert!(map.cannot_exercise("Refund").is_none());
}

#[test]
fn an_action_map_says_what_is_wrong_and_what_to_write() {
    let cases = [
        // A read is not an action, whatever it is called.
        (
            "calls: { A: { GET: api/state, expect: 200 } }",
            "it only reads",
        ),
        ("calls: { A: { sql: SELECT 1 } }", "internal: [Name]"),
        ("calls: { A: { type: sleep, seconds: 1 } }", "it only reads"),
        (
            "calls: { A: { wait: { sql: SELECT 1, expect: [{ path: 0.a, equals: 1 }] } } }",
            "it only reads",
        ),
        ("simulated: { A: { sql: SELECT 1 } }", "it only reads"),
        (
            "calls: { A: { GET: api/a, expect: 200, has_effect: false } }",
            "it only reads",
        ),
        (
            "calls: { A: { sql: SELECT 1, has_effect: true } }",
            "has_effect is for a GET",
        ),
        // Who does it has to be who the section says.
        (
            "calls: { A: { sql_write: DELETE FROM a } }",
            "Move it to 'simulated'",
        ),
        (
            "calls: { A: { type: http, provider: bank, method: POST, path: /pay, expect: 200 } }",
            "'simulated'",
        ),
        (
            "simulated: { A: { POST: api/a, expect: 200 } }",
            "move it to 'calls'",
        ),
        (
            "simulated: { A: { type: exec, command: ./pay } }",
            "move it to 'calls'",
        ),
        (
            "simulated: { A: { sql_write: DELETE FROM a, refused: [409] } }",
            "only goes in 'calls'",
        ),
        (
            "calls: { A: { steps: [{ POST: api/a, expect: 200 }, { sql_write: DELETE FROM a }] } }",
            "after the last request",
        ),
        (
            "calls: { A: { type: http_concurrent, requests: [] } }",
            "http_concurrent does not go",
        ),
        // One list, one place for each action.
        (
            "calls: { A: { POST: api/a, expect: 200 } }\ninternal: [A]",
            "'A' is there twice",
        ),
        (
            "calls: { A: { POST: api/a, expect: 200 } }\nformal: { hidden_actions: [B] }",
            "under 'internal'",
        ),
        ("internal: [A]", "at least one action under 'calls'"),
        // A wait has to wait for something.
        ("internal: [{ A: { sql: SELECT 1 } }]", "needs 'expect'"),
        (
            "internal: [{ A: { POST: api/a, expect: 200 } }]",
            "a wait only reads",
        ),
        (
            "internal: [{ A: { sql: SELECT 1, save: { id: 0.id } }, B: {} }]",
            "every item",
        ),
        // The map ties the step to its action by itself.
        (
            "calls: { A: { POST: api/a, expect: 200, observe: { action: A } } }",
            "remove observe.action",
        ),
        (
            "calls: { A: { steps: [{ GET: api/a, expect: 200, observe: {} }, { POST: api/a, expect: 200 }] } }",
            "after which the action",
        ),
        (
            "calls: { A: { refused: [409], steps: [{ POST: api/a, expect: 202 }, { wait: { sql: SELECT 1, expect: [{ path: 0.a, equals: 1 }] } }] } }",
            "observed at step 2",
        ),
        (
            "calls: { A: { POST: api/a, expect: [200, 409] } }",
            "409 can mean two things",
        ),
        (
            "calls: { A: { POST: api/a, expect: 200 } }",
            "nothing reads the state of the service after 'A'",
        ),
        (
            "calls: { A: { POST: api/a, expect: 200 } }\nformal: { initial: { state: { x: 0 } } }",
            "nothing reads",
        ),
        (
            "calls: { A: { POST: api/a, expect: 200 } }\nformal: { hidden: 4 }",
            "no action is under 'internal'",
        ),
        (
            "calls: { A: { POST: api/a, expect: 200 } }\ninternal: [B]\nformal: { hidden: 0 }",
            "no room",
        ),
        // The short form.
        ("calls: { A: { POST: api, expect: 200 } }", "has no path"),
        (
            "calls: { A: { POST: api/a, GET: api/b, expect: 200 } }",
            "one of the short keys",
        ),
        (
            "calls: { A: { POST: api/a, path: /b, expect: 200 } }",
            "'path' is already given",
        ),
        (
            "calls: { A: { persona: x, steps: [{ POST: api/a, expect: 200 }] } }",
            "'persona' goes inside",
        ),
        (
            "calls: { A: [{ POST: api/a, expect: 200 }] }",
            "under 'steps'",
        ),
        (
            "base: nowhere.yaml\ncalls: { A: { POST: api/a, expect: 200 } }",
            "nowhere.yaml",
        ),
    ];
    for (yaml, part) in cases {
        let err = format!("{:#}", ActionMap::parse_str(yaml).unwrap_err());
        assert!(
            err.contains(part),
            "{yaml}\n  expected: {part}\n  got: {err}"
        );
    }
    let reads = "\nformal: { probes: { p: { type: sql, query: SELECT 1 } }, initial: { state: { x: { from: probe.p.x } } } }";
    for yaml in [
        "calls: { A: { GET: api/confirm, expect: 200, has_effect: true } }",
        "calls: { A: { type: sqs, action: send_message, queue: q } }",
        "calls: { A: { type: chaos, action: flush, provider: bank } }",
        "calls: { A: { steps: [{ sql_write: DELETE FROM a }, { POST: api/a, expect: 201 }, { wait: { sql: SELECT 1, expect: [{ path: 0.a, equals: 1 }] } }] } }",
        "calls: { A: { POST: api/a, expect: 200 } }\ninternal: [B, { C: { sql: SELECT 1, save: { id: 0.id } } }]",
        "simulated: { A: { type: clock, action: { advance: { seconds: 60 } } } }",
    ] {
        let yaml = format!("{yaml}{reads}");
        ActionMap::parse_str(&yaml).unwrap_or_else(|e| panic!("{yaml}: {e:#}"));
    }
}

#[test]
fn a_v2_map_is_refused_with_the_sections_its_actions_go_to() {
    let old = r#"
actions:
  Open: { steps: [{ type: http, service: api, method: POST, path: /open, expect: { status: 201 } }] }
  Consume: { steps: [{ type: sql, query: SELECT 1 }] }
  Settle: { steps: [] }
  BankPays: { steps: [{ type: sql_write, statement: UPDATE a SET b = 1 }] }
"#;
    let err = ActionMap::parse_str(old).unwrap_err().to_string();
    for part in [
        "calls: Open ",
        "internal: Consume, Settle ",
        "simulated: BankPays ",
    ] {
        assert!(err.contains(part), "{err}");
    }
}

#[test]
fn a_map_starts_from_the_requires_and_formal_of_its_base() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("specs")).unwrap();
    std::fs::write(
        tmp.path().join("specs/wallet.yaml"),
        r#"
id: wallet
title: t
source: s
requires: { services: [wallet], env: { A: "1", B: "2" } }
formal:
  spec: WalletLedger.tla
  hidden: 9
  hidden_actions: [Refund]
  probes:
    state: { type: http, service: wallet, method: GET, path: /state }
  observe_defaults:
    probes: [state]
    state: { available: { from: probe.state.available, as: int }, status: { from: probe.state.status } }
  initial: {}
steps: []
"#,
    )
    .unwrap();
    let path = tmp.path().join("wallet-map.yaml");
    std::fs::write(
        &path,
        r#"
base: specs/wallet.yaml
requires: { env: { B: "3" } }
formal:
  observe_defaults: { state: { available: { from: probe.state.balance } } }
calls:
  OpenAndDebit: { POST: wallet/tx/open, expect: 200 }
internal: [Approve]
"#,
    )
    .unwrap();
    let map = ActionMap::load(&path).unwrap();
    assert_eq!(map.id_prefix, "wallet-map");
    assert_eq!(map.requires.services, ["wallet"]);
    assert_eq!(map.requires.env["A"], "1");
    assert_eq!(map.requires.env["B"], "3");
    let formal = map.formal_spec("WalletLedger.tla".to_string(), None, 0);
    // What may go unobserved is only what this map calls internal.
    assert_eq!(formal.hidden_actions, ["Approve"]);
    assert_eq!(formal.hidden, Some(16));
    // A projection is replaced whole, and the ones next to it stay.
    let state = &formal.observe_defaults.unwrap().state;
    assert_eq!(state["available"], json!({ "from": "probe.state.balance" }));
    assert_eq!(state["status"], json!({ "from": "probe.state.status" }));

    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("  observe_defaults: { state: { available: { from: probe.state.balance } } }", "  observe_defaults: null\n  initial: { probes: [state], state: { status: { from: probe.state.status } } }")).unwrap();
    assert!(
        ActionMap::load(&path)
            .unwrap()
            .formal
            .observe_defaults
            .is_none()
    );

    std::fs::write(tmp.path().join("specs/wallet.yaml"), "id: x").unwrap();
    let err = format!("{:#}", ActionMap::load(&path).unwrap_err());
    assert!(err.contains("has to be a reproduction spec"), "{err}");
}

/// The typed step and the one in a map, still YAML, have to be read the same way.
#[test]
fn who_acts_in_a_step_is_the_same_before_and_after_it_is_rendered() {
    use crate::spec::Actor::{Reader, Service, Test};
    let steps = [
        (
            "{ type: http, name: a, service: s, method: POST, path: /, expect: { status: 200 } }",
            Some(Service),
        ),
        (
            "{ type: http, name: a, service: s, method: GET, path: /, expect: { status: 200 } }",
            Some(Reader),
        ),
        (
            "{ type: http, name: a, provider: p, method: PUT, path: /, expect: { status: 200 } }",
            Some(Test),
        ),
        ("{ type: sql, name: a, query: q }", Some(Reader)),
        ("{ type: sql_write, name: a, statement: q }", Some(Test)),
        ("{ type: redis, name: a, key: k }", Some(Reader)),
        ("{ type: redis_write, name: a, delete: [k] }", Some(Test)),
        (
            "{ type: log, name: a, service: s, contains: x }",
            Some(Reader),
        ),
        ("{ type: sleep, name: a, seconds: 1 }", None),
        ("{ type: compute, name: a, save: x }", None),
        (
            "{ type: wait_until, name: a, timeout_s: 1, step: { type: sql, name: b, query: q } }",
            Some(Reader),
        ),
        ("{ type: exec, name: a, command: c }", Some(Service)),
        (
            "{ type: dynamodb, name: a, action: query, table: t }",
            Some(Reader),
        ),
        (
            "{ type: dynamodb, name: a, action: put_item, table: t }",
            Some(Test),
        ),
        (
            "{ type: sqs, name: a, action: send_message, queue: q }",
            Some(Service),
        ),
        (
            "{ type: sqs, name: a, action: receive_message, queue: q }",
            Some(Reader),
        ),
        (
            "{ type: chaos, name: a, action: flush, provider: p }",
            Some(Service),
        ),
        (
            "{ type: chaos, name: a, action: set_fault, provider: p }",
            Some(Test),
        ),
        ("{ type: clock, name: a, action: reset }", Some(Test)),
    ];
    for (yaml, actor) in steps {
        let raw: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(crate::spec::Actor::of_yaml(&raw).unwrap(), actor, "{yaml}");
        let typed: Step = serde_yaml::from_value(raw).unwrap_or_else(|e| panic!("{yaml}: {e}"));
        assert_eq!(typed.actors(), Vec::from_iter(actor), "{yaml}");
    }
}

#[test]
fn a_step_reads_what_can_be_read_when_it_runs() {
    let map = |defaults: &str| {
        format!(
            r#"
requires: {{ services: [wallet] }}
formal:
  probes:
    wallet_state: {{ type: http, service: wallet, method: GET, path: /state }}
    receipt: {{ type: http, service: wallet, method: GET, path: "/receipt/{{{{id}}}}" }}
  {defaults}
calls:
  OpenAndDebit: {{ POST: wallet/tx/open, expect: 200 }}
  Approve: {{ POST: wallet/tx/approve, expect: 200, save: {{ id: id }} }}
"#
        )
    };
    let spec = |defaults: &str| only_spec(&synthesize_refund(&map(defaults), "Approve").unwrap());
    let state = |step: &Step| json!(step.observe().unwrap().state);

    // `receipt` needs an id that only the approval saves, so the first step goes without it.
    let late = spec(
        "observe_defaults: { probes: [wallet_state, receipt], state: { available: { from: probe.wallet_state.available }, debits: { from: probe.receipt.debits } } }\n  initial: {}",
    );
    let formal = late.formal.as_ref().unwrap();
    assert!(formal.observe_defaults.is_none());
    let available = json!({ "from": "probe.wallet_state.available" });
    assert_eq!(
        json!(formal.initial.as_ref().unwrap().state),
        json!({ "available": available })
    );
    assert_eq!(state(&late.steps[0]), json!({ "available": available }));
    let both = json!({ "available": available, "debits": { "from": "probe.receipt.debits" } });
    assert_eq!(state(&late.steps[1]), both);

    // Neither can `formal.initial`, even when the only step saves it first.
    let map = map("observe_defaults: { probes: [wallet_state, receipt], state: { available: { from: probe.wallet_state.available }, debits: { from: probe.receipt.debits } } }\n  initial: {}")
        .replace("tx/open, expect: 200", "tx/open, expect: 200, save: { id: id }");
    let first = only_spec(&synthesize_refund(&map, "OpenAndDebit").unwrap());
    assert!(first.formal.as_ref().unwrap().observe_defaults.is_none());
    assert_eq!(state(&first.steps[0]), both);

    // A list is read whole or not at all.
    let pair = json!([{ "from": "probe.wallet_state.a" }, { "from": "probe.receipt.b" }]);
    let lists = spec(&format!(
        "initial: {{ probes: [wallet_state, receipt], state: {{ available: {pair}, debits: [{{ from: probe.wallet_state.a }}, 1] }} }}"
    ));
    assert_eq!(
        json!(
            state(&lists.steps[0])
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>()
        ),
        json!(["debits"])
    );
    assert_eq!(state(&lists.steps[1])["available"], pair);

    // A constant in the defaults is for every step. In `formal.initial` it is for that state only,
    // and what is read next to it stays.
    let t1 = json!({ "from": "probe.wallet_state.status.t1" });
    let defaults = spec(&format!(
        "observe_defaults: {{ probes: [wallet_state], state: {{ status: {{ t1: {t1}, t2: NONE }} }} }}\n  initial: {{}}"
    ));
    assert!(defaults.formal.as_ref().unwrap().observe_defaults.is_some());
    assert_eq!(state(&defaults.steps[0]), json!({}));
    let initial = spec(&format!(
        "initial: {{ probes: [wallet_state], state: {{ status: {{ t1: {t1}, t2: NONE }} }} }}"
    ));
    assert_eq!(
        state(&initial.steps[0]),
        json!({ "status": { "t1": t1, "...": 0 } })
    );
}

#[test]
fn suite_uncovered_checks_the_names_in_the_map() {
    let tmp = tempfile::tempdir().unwrap();
    let tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let suite = json!({ "formal_coverage": [{ "spec": "WalletLedger.tla", "spec_path": display_path(&tla), "uncovered_actions": [] }] });
    let (map_path, suite_path) = (tmp.path().join("m.yaml"), tmp.path().join("suite.json"));
    std::fs::write(&suite_path, suite.to_string()).unwrap();
    for (internal, part) in [
        ("Aprove", "'Aprove' is not an action"),
        ("Next", "without a name"),
    ] {
        let map = wallet_map(&["OpenAndDebit"], &format!("internal: [{internal}]"));
        std::fs::write(&map_path, map).unwrap();
        let err = synthesize(&SynthesizeOptions {
            spec: None,
            cfg: None,
            map: &map_path,
            out: None,
            mode: SynthesizeMode::SuiteUncovered,
            target_action: None,
            suite: Some(&suite_path),
            max_states: 1000,
            max_depth: 10,
            concurrent: false,
            formal_defaults: &FormalDefaults::default(),
            search_roots: &[],
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains(part), "{err}");
    }
}

#[test]
fn a_map_is_read_whole_before_anything_runs() {
    let map = |steps: &str| {
        let reads = "formal:\n  probes: { p: { type: http, service: api, method: GET, path: /s } }\n  initial: { probes: [p], state: { x: { from: probe.p.x } } }\n";
        ActionMap::parse_str(&format!("requires: {{ services: [api] }}\n{reads}{steps}"))
    };
    // Every error, each with its action.
    let err = map(r#"
calls:
  Open: { POST: api/open, expect: 201 }
  Pay: { POST: api/pay, expect: { json: { ok: true } } }
  Ship: { steps: [{ POST: api/ship, expect: 200 }, { sql: "SELECT 1; SELECT 2" }] }
  Track: { GET: api/track, expect: 200 }
  Bill: { POST: other/bill, expect: "{{state.code}}", timeout: 3 }
internal:
  - Settle: { GET: api/state, expect: 200, interval_s: 0.05 }
  - Expire: { GET: api/state, expect: { body: [] } }
  - Refund: { sql: SELECT 1, expect: [{ path: a, equals: 1 }], interval_s: 5, timeout_s: 1 }
"#)
    .unwrap_err()
    .to_string();
    assert!(err.starts_with("7 problems"), "{err}");
    for part in [
        "calls.Pay: unknown field `json`",
        "calls.Ship, step 2: ",
        "calls.Track: it only reads",
        "calls.Bill: unknown field `timeout`",
        "internal.Settle: ",
        "internal.Expire: ",
        "missing field `status`",
        "internal.Refund: ",
    ] {
        assert!(err.contains(part), "{part}\n{err}");
    }
    assert!(!err.contains("Open"), "{err}");

    // What only the model can tell is left for when it does.
    map(r#"
calls:
  A: { POST: "api/{{param.0}}/x", expect: "{{state.code}}", body: { n: "{{param.0}}" } }
  B: { POST: api/x, expect: { status: { one_of: "{{state.codes}}" } } }
  C: { type: http, service: "{{param.0}}", method: POST, path: /x, expect: 200 }
  D: { POST: api/x, expect: 200, save: { "id_{{param.0}}": id } }
  E: { steps: [{ type: sleep, seconds: "{{state.wait}}" }, { POST: "api/x/{{D_id}}", expect: 200 }] }
simulated:
  F: { sql_write: "UPDATE a SET b = {{state.b.{{param.0}}}}", rows: "{{state.rows}}" }
  G: { type: clock, action: { advance: { seconds: "{{param.0}}" } } }
"#)
    .unwrap();
    // A variable that a step saves is a text, and the model does not change that.
    let err = map("simulated: { F: { sql_write: DELETE FROM a, rows: \"{{n}}\" } }").unwrap_err();
    assert!(
        err.to_string().contains("simulated.F: invalid type"),
        "{err}"
    );
}

/// Where a value comes from the model, a guard on that value says nothing about the map.
#[test]
fn a_right_map_is_never_refused_for_what_the_model_fills() {
    let config = crate::config::ProjectConfig::parse_str(
        r#"
version: 2
services: { api: { url: "http://127.0.0.1:1" } }
personas:
  t1: { service: api, auth: { type: http_login, path: /login, body: { u: a }, token_path: t } }
"#,
    )
    .unwrap();
    let problems = |action: &str| {
        let yaml = format!(
            "requires: {{ services: [api] }}\nformal:\n  spec: ../elsewhere/M.tla\n  cfg: ../M.cfg\n  probes: {{ p: {{ type: http, service: api, method: GET, path: /s }} }}\n  initial: {{ probes: [p], state: {{ x: {{ from: probe.p.x }} }} }}\ncalls:\n  Ok: {{ POST: api/ok, expect: 200 }}\n{action}\n"
        );
        match ActionMap::parse_str(&yaml) {
            Ok(map) => step_problems(&map, Some(&config)).join("; "),
            Err(e) => format!("{e:#}"),
        }
    };
    for right in [
        r#"  A: { POST: api/a, persona: "{{param.0}}", body: { t: "{{param.0}}" }, expect: 200 }"#,
        r#"  A: { type: http, service: "{{param.0}}", method: POST, path: /a, body: { t: "{{param.0}}" }, expect: 200 }"#,
        r#"  A: { POST: "{{param.0}}/pay", body: { t: "{{param.1}}" }, expect: 200 }"#,
        r#"  A: { type: http, service: api, method: POST, path: "{{param.0}}", body: { t: "{{param.1}}" }, expect: 200 }"#,
        r#"  A: { POST: api/a, headers: { authorization: "Bearer {{param.0}}" }, expect: 200 }"#,
        r#"  A: { POST: api/a, basic: { username: "{{param.0}}", password: "{{param.1}}" }, expect: 200 }"#,
        r#"  A: { POST: api/a, expect: 200, save: { id: { path: a, regex: "{{param.0}}" } } }"#,
        r#"  A: { POST: api/a, expect: { status: 200, raw: { integrity: "{{param.0}}" } } }"#,
        r#"  A: { type: exec, command: echo, args: "{{state.args}}", timeout_s: "{{param.0}}" }"#,
        r#"  A: { POST: api/a, expect: { status: 200, body: [{ path: a, equals: "{{param.0}}" }, { path: b, one_of: ["{{param.0}}"] }, { path: c, length: "{{param.1}}" }] } }"#,
        r#"internal: [{ A: { GET: api/a, expect: 200, timeout_s: 2, interval_s: "{{param.0}}" } }]"#,
    ] {
        assert_eq!(problems(right), "", "{right}");
    }
    // The rest of the same steps is still read.
    for (wrong, part) in [
        (
            r#"  A: { POST: api/a, body: { t: "{{param.0}}" }, expect: OK }"#,
            "calls.A: data did not match",
        ),
        (
            r#"  A: { POST: api/a, body: { a: "{{param.0}}", b: "{{param.1}}", c: "{{param.2}}", d: "{{param.3}}" }, expect: { json: 1 } }"#,
            "unknown field `json`",
        ),
        (
            r#"  A: { POST: api/a, name: "pay-{{param.0}}", persona: nobody, expect: 200 }"#,
            "nobody",
        ),
        (
            r#"  A: { POST: api/a, body: { t: "{{param.0}}" }, expect: 200, save: { a-b: id } }"#,
            "a-b",
        ),
        (
            r#"internal: [{ A: { sql: "SELECT '{{param.0}}'", expect: [{ path: a, equals: 1 }], timeout_s: 2, interval_s: 5 } }]"#,
            "interval_s must be",
        ),
    ] {
        let found = problems(wrong);
        assert!(found.contains(part), "{wrong}\n{found}");
    }
}

/// A name that some step may save is never refused, also when the model gives a part of it.
#[test]
fn only_a_name_that_nothing_saves_is_refused() {
    let map = |save: &str, probe: &str, state: &str| {
        ActionMap::parse_str(&format!(
            r#"
requires: {{ services: [shop] }}
formal:
  probes:
    order: {probe}
    spare: {{ type: sql, query: "SELECT '{{{{gone}}}}'" }}
  observe_defaults: {{ probes: [order], state: {{ paid: {state} }} }}
calls:
  Pay:
    POST: shop/pay
    expect: 200
    save: {save}
"#
        ))
        .map_err(|e| format!("{e:#}"))
    };
    let read = "{ from: probe.order.paid }";
    let sql = |name: &str| format!("{{ type: sql, query: \"SELECT '{name}'\" }}");
    for (save, probe, state) in [
        ("{ id: id }", sql("{{id}}"), read),
        ("{ \"id_{{param.0}}\": id }", sql("{{id_t1}}"), read),
        ("{ id: id }", sql("x"), "{ from: \"var.{{id}}\" }"),
        (
            "{ id: id }",
            sql("x"),
            "{ \"{{id}}\": { from: probe.order.paid } }",
        ),
        (
            "{ id: id }",
            "{ type: dynamodb, action: scan, table: \"t-{{run_id}}-{{containers.db.port}}\" }"
                .into(),
            read,
        ),
        ("{ run_id: id }", sql("{{run_id}}"), read),
        ("{ action: id }", sql("{{action}}"), read),
    ] {
        let ok = map(save, &probe, state);
        assert!(ok.is_ok(), "{save} {probe} {state}: {}", ok.unwrap_err());
    }
    for (probe, state, says) in [
        (
            sql("{{di}}"),
            read,
            "formal.probes.order: nothing saves '{{di}}'",
        ),
        (
            sql("{{run_id}}"),
            read,
            "a probe of type sql does not know '{{run_id}}'",
        ),
        (
            sql("{{slot}}"),
            read,
            "Only probes of type exec, dynamodb and sqs",
        ),
        (
            sql("x"),
            "{ from: var.di }",
            "formal.observe_defaults: nothing saves '{{di}}'",
        ),
        (
            "{ type: dynamodb, action: scan, table: \"t-{{run_di}}\" }".into(),
            read,
            "nothing saves '{{run_di}}'",
        ),
        (
            sql("{{param.0}}"),
            read,
            "formal.probes.order: '{{param.0}}' is of one step",
        ),
        (
            sql("{{action}}"),
            read,
            "formal.probes.order: '{{action}}' is of one step",
        ),
        (
            sql("x"),
            "\"{{state.x}}\"",
            "formal.observe_defaults: '{{state.x}}' is of one step",
        ),
        (
            sql("x"),
            "{ from: probe.oredr.paid }",
            "there is no probe 'oredr'",
        ),
    ] {
        let why = map("{ id: id }", &probe, state).unwrap_err();
        assert!(why.contains(says), "wanted {says}: {why}");
        assert!(!why.contains("gone"), "{why}");
    }
}

/// The names in the `observe` of a step are looked at too, also with a part that the model gives.
#[test]
fn the_names_of_every_step_are_looked_at() {
    let map = |name: &str, own: &str| {
        ActionMap::parse_str(&format!(
            r#"
requires: {{ services: [shop] }}
formal:
  probes: {{ order: {{ type: sql, query: "SELECT '{name}'" }} }}
  observe_defaults: {{ probes: [order], state: {{ paid: {{ from: probe.order.paid }} }} }}
calls:
  Pay:
    steps:
      - type: http
        service: shop
        method: POST
        path: /pay
        expect: {{ status: 200 }}
        save: {{ id_t1: id }}
      - type: http
        service: shop
        method: POST
        path: /b
        expect: {{ status: 200 }}
        observe: {{ state: {{ seen: {{ from: "{own}" }} }} }}
"#
        ))
        .map_err(|e| format!("{e:#}"))
    };
    let ok = map("{{id_t1}}", "var.id_{{param.0}}");
    assert!(ok.is_ok(), "{}", ok.unwrap_err());
    let why = map("{{maed}}", "var.typo_{{param.0}}").unwrap_err();
    assert!(why.contains("nothing saves '{{maed}}'"), "{why}");
    assert!(
        why.contains("calls.Pay: observe: nothing saves '{{typo_*}}'"),
        "{why}"
    );
}
