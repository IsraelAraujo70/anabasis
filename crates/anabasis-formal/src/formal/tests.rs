use std::collections::BTreeMap;

use everystate::conform::REST_KEY;
use serde_json::Value;

use super::*;
use anabasis_core::spec::{FormalMode, FormalSpec, ObserveDefaults, ObserveSpec};
use serde_json::json;

#[test]
fn verdict_effect_matrix_matches_contract() {
    assert_eq!(
        verdict_effect_for(FormalMode::Strict, FormalStatus::Conforms),
        VerdictEffect::Pass
    );
    assert_eq!(
        verdict_effect_for(FormalMode::Strict, FormalStatus::Mismatch),
        VerdictEffect::Fail
    );
    assert_eq!(
        verdict_effect_for(FormalMode::Strict, FormalStatus::Invariant),
        VerdictEffect::Fail
    );
    for inc in [
        FormalStatus::Limit,
        FormalStatus::TraceError,
        FormalStatus::Assumption,
        FormalStatus::Error,
    ] {
        assert_eq!(
            verdict_effect_for(FormalMode::Strict, inc),
            VerdictEffect::Inconclusive
        );
    }
    for any in [
        FormalStatus::Conforms,
        FormalStatus::Mismatch,
        FormalStatus::Invariant,
        FormalStatus::Limit,
        FormalStatus::TraceError,
        FormalStatus::Assumption,
        FormalStatus::Error,
    ] {
        assert_eq!(
            verdict_effect_for(FormalMode::Advisory, any),
            VerdictEffect::Advisory
        );
    }
}

#[test]
fn project_observation_supports_all_sources_coercions_and_rest_key() {
    let obs: ObserveSpec = serde_yaml::from_str(
        r#"
action: "{{act}}"
params: ["{{tx}}"]
probes: [wallet, tx]
state:
  available:
    from: probe.wallet.0.available_cents
    as: int
    divide_by: 100
  status:
    "{{tx}}":
      from: probe.tx.0.status
      map:
        PENDING_APPROVAL: PROCESSING
      default: "NONE"
    "...": 0
  boundTo:
    from: step.deviceId
    map:
      dev-uuid-1: a
    default: "NONE"
  optionalFlag:
    from: step.missingField
    omit_if_null: true
  caps:
    from: step.capabilities
    as: set
  ordered:
    from: step.capabilities
    as: list
  active:
    from: var.is_active
    as: bool
  note: "tx={{tx}}"
"#,
    )
    .unwrap();

    let step_out = json!({
        "deviceId": "dev-uuid-1",
        "capabilities": ["PERSONAL_DOCUMENT", "LIVENESS", "LIVENESS"]
    });
    let probes = BTreeMap::from([
        (
            "wallet".to_string(),
            json!([{ "available_cents": "500.00" }]),
        ),
        ("tx".to_string(), json!([{ "status": "PENDING_APPROVAL" }])),
    ]);
    let vars = BTreeMap::from([
        ("act".to_string(), "OpenAndDebit".to_string()),
        ("tx".to_string(), "t1".to_string()),
        ("is_active".to_string(), "true".to_string()),
    ]);
    let ctx = ProjectionContext {
        step_output: Some(&step_out),
        probe_outputs: &probes,
        vars: &vars,
        step_index: Some(2),
        step_name: Some("debit wallet"),
    };

    let projected = project_observation(&obs, &ctx).unwrap();
    assert_eq!(projected.action.as_deref(), Some("OpenAndDebit"));
    assert_eq!(projected.params, Some(json!(["t1"])));
    assert_eq!(projected.step_index, Some(2));
    assert_eq!(projected.step_name.as_deref(), Some("debit wallet"));
    assert_eq!(projected.state["available"], json!(5));
    assert_eq!(
        projected.state["status"],
        json!({"t1": "PROCESSING", "...": 0})
    );
    assert_eq!(projected.state["boundTo"], json!("a"));
    assert!(!projected.state.contains_key("optionalFlag"));
    assert_eq!(
        projected.state["caps"],
        json!(["LIVENESS", "PERSONAL_DOCUMENT"])
    );
    assert_eq!(
        projected.state["ordered"],
        json!(["PERSONAL_DOCUMENT", "LIVENESS", "LIVENESS"])
    );
    assert_eq!(projected.state["active"], json!(true));
    assert_eq!(projected.state["note"], json!("tx=t1"));

    let line = projected.to_jsonl_line().unwrap();
    assert!(!line.contains('\n'));
    let parsed: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["action"], "OpenAndDebit");
    assert_eq!(parsed["state"]["status"][REST_KEY], 0);
}

#[test]
fn divide_by_preserves_fractional_mismatch_and_rejects_zero() {
    let obs_non_exact: ObserveSpec = serde_yaml::from_str(
        r#"
state:
  available:
    from: step.cents
    as: int
    divide_by: 100
"#,
    )
    .unwrap();
    let probes = BTreeMap::new();
    let vars = BTreeMap::new();
    let out = json!({"cents": 450});
    let ctx = ProjectionContext {
        step_output: Some(&out),
        probe_outputs: &probes,
        vars: &vars,
        step_index: Some(1),
        step_name: Some("s1"),
    };
    let proj = project_observation(&obs_non_exact, &ctx).unwrap();
    assert_eq!(proj.state["available"], json!(4.5));

    let obs_zero: ObserveSpec = serde_yaml::from_str(
        r#"
state:
  available:
    from: step.cents
    divide_by: 0
"#,
    )
    .unwrap();
    assert!(project_observation(&obs_zero, &ctx).is_err());
}

#[test]
fn literal_record_with_from_field_is_not_misread_as_descriptor() {
    let obs: ObserveSpec = serde_yaml::from_str(
        r#"
state:
  edge:
    from: CREATED
    to: IN_PROGRESS
"#,
    )
    .unwrap();
    let probes = BTreeMap::new();
    let vars = BTreeMap::new();
    let ctx = ProjectionContext {
        step_output: None,
        probe_outputs: &probes,
        vars: &vars,
        step_index: None,
        step_name: None,
    };
    let proj = project_observation(&obs, &ctx).unwrap();
    assert_eq!(
        proj.state["edge"],
        json!({"from": "CREATED", "to": "IN_PROGRESS"})
    );
}

#[test]
fn format_tla_constant_renders_scalars_sets_records_and_model_values() {
    assert_eq!(format_tla_constant(&json!(42)).unwrap(), "42");
    assert_eq!(format_tla_constant(&json!(true)).unwrap(), "TRUE");
    assert_eq!(format_tla_constant(&json!("PIX")).unwrap(), "\"PIX\"");
    assert_eq!(
        format_tla_constant(&json!(["a", "b"])).unwrap(),
        "{\"a\", \"b\"}"
    );
    assert_eq!(format_tla_constant(&json!({"$model": "t1"})).unwrap(), "t1");
    assert_eq!(
        format_tla_constant(&json!({"model_values": ["t1", "t2"]})).unwrap(),
        "{t1, t2}"
    );
    assert_eq!(
        format_tla_constant(&json!({"amount": 1, "flow": "PIX"})).unwrap(),
        "[amount |-> 1, flow |-> \"PIX\"]"
    );
    assert!(format_tla_constant(&Value::Null).is_err());
}

#[test]
fn project_observation_with_defaults_merges_and_projects_cleanly() {
    let defaults: ObserveDefaults = serde_yaml::from_str(
        r#"
probes: [wallet_state]
state:
  available: { from: probe.wallet_state.available, as: int }
  status:
    t1: { from: probe.wallet_state.status.t1 }
    "...": 0
"#,
    )
    .unwrap();
    let obs: ObserveSpec = serde_yaml::from_str(
        r#"
action: Approve
params: [t1]
state:
  status:
    t1: "APPROVED"
"#,
    )
    .unwrap();
    let probes = BTreeMap::from([(
        "wallet_state".to_string(),
        json!({ "available": 6, "status": { "t1": "PROCESSING" } }),
    )]);
    let vars = BTreeMap::new();
    let ctx = ProjectionContext {
        step_output: None,
        probe_outputs: &probes,
        vars: &vars,
        step_index: Some(2),
        step_name: Some("approve-t1"),
    };
    let projected = project_observation_with_defaults(&obs, Some(&defaults), &ctx).unwrap();
    assert_eq!(projected.action.as_deref(), Some("Approve"));
    assert_eq!(projected.params, Some(json!(["t1"])));
    assert_eq!(projected.state["available"], json!(6));
    assert_eq!(
        projected.state["status"],
        json!({ "t1": "APPROVED", "...": 0 })
    );
}

#[test]
fn the_risk_of_an_action_does_not_depend_on_what_else_is_uncovered() {
    let dir = tempfile::tempdir().unwrap();
    let module = "---- MODULE Risk ----\nEXTENDS Integers\nVARIABLES a, b\nvars == <<a, b>>\n\
        Init == a = 0 /\\ b = 0\n\
        Up == a < 2 /\\ a' = a + 1 /\\ UNCHANGED b\n\
        Mark == b' = 1 /\\ UNCHANGED a\n\
        Both == a = 2 /\\ a' = 0 /\\ b' = 1 - b\n\
        Next == Up \\/ Mark \\/ Both\n\
        Spec == Init /\\ [][Next]_vars\n\
        Small == a >= 0\n====\n";
    std::fs::write(dir.path().join("Risk.tla"), module).unwrap();
    std::fs::write(
        dir.path().join("Risk.cfg"),
        "SPECIFICATION Spec\nINVARIANTS Small\n",
    )
    .unwrap();
    let formal: FormalSpec =
        serde_yaml::from_str("spec: Risk.tla\nhidden: 0\n").expect("formal spec");
    let roots = vec![dir.path().to_path_buf()];
    let risk_with = |covered: &'static [&'static str]| {
        let (formal, roots) = (formal.clone(), roots.clone());
        run_in_everystate_thread(move || {
            let loaded = load_model(&formal, &Default::default(), &roots)?;
            let mut report =
                compute_model_coverage_on_model(&loaded, &[], WitnessBudget::default()).unwrap();
            report
                .uncovered_actions
                .retain(|u| !covered.contains(&u.action.as_str()));
            Ok::<_, FormalLoadError>(risk_of_report(&loaded, &report).unwrap())
        })
        .unwrap()
    };
    let all = risk_with(&[]);
    let some = risk_with(&["Up", "Mark"]);
    let both = |r: &ModelRisk| {
        r.actions
            .iter()
            .find(|a| a.action == "Both")
            .unwrap()
            .clone()
    };
    assert_eq!(both(&all), both(&some));
    assert_eq!(both(&all).changes, ["a", "b"]);
    assert_eq!(both(&all).guarded_by, ["Small"]);
    assert_eq!(some.actions.len(), 1);
}
