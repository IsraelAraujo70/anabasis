//! Integration tests for `anabasis::formal` (`everystate::conform` bridge).
//!
//! Covers:
//! 1. Self-contained TLA+ fixtures in `tests/fixtures/formal/` (always run in CI):
//!    - Valid trace with `REST_KEY`, hidden steps, stuttering, `library_paths`,
//!      inline config overrides, and full projection features (`map`, `default`,
//!      `omit_if_null`, `divide_by`, `as`, `{{var}}`).
//!    - Illegal transition (`mismatch`) with `before`/`nearest`/`enabled` diagnostics
//!      and `strict` vs `advisory` verdict effects.
//!    - Invariant violation (`invariant`) with `invariant_name` and counterexample.
//!    - Suite model coverage (`compute_model_coverage`) with shortest-path witnesses
//!      verified back through `check_formal_trace`, unreachable actions, and
//!      budget-bounded `unreachable_within_budget` reporting.
//!    - Redacted atomic `formal.json` output (`write_formal_report`).
//!    - Structured load/compile errors (`FormalLoadError`).
//! 2. Two larger models of the same folder, `Shipment.tla` and `UploadLink.tla`: a flow with
//!    a third party that answers later, and requests that read and write in separate steps.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anabasis::config::FormalDefaults;
use anabasis::formal::{
    CoveredAction, FormalLoadErrorKind, FormalReport, FormalStatus, GapKind, ProjectedObservation,
    ProjectionContext, SuiteFormalRun, VerdictEffect, WitnessBudget, WitnessStatus,
    check_formal_trace, compute_model_coverage, compute_model_coverage_and_risk,
    project_observation, validate_model, write_formal_report,
};
use anabasis::spec::{Actor, FormalMode, FormalSpec, ObserveSpec};
use serde_json::{Value, json};

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("formal")
}

fn wallet_defaults() -> FormalDefaults {
    FormalDefaults {
        library_paths: vec!["lib".to_string()],
        default_hidden: 0,
        default_stutter: true,
        default_limit: 100_000,
        priority_models: Vec::new(),
    }
}

fn wallet_formal_spec(mode: FormalMode) -> FormalSpec {
    FormalSpec {
        spec: "WalletLedger.tla".to_string(),
        cfg: None, // auto-discovers WalletLedger.cfg
        specification: None,
        init: None,
        next: None,
        constants: BTreeMap::new(),
        invariants: Vec::new(),
        hidden: None,
        hidden_actions: Vec::new(),
        stutter: None,
        limit: None,
        constraints: None,
        mode,
        probes: BTreeMap::new(),
        observe_defaults: None,
        initial: None,
    }
}

/// Lets any action of the model happen unobserved: these traces skip internal steps.
fn allow_hidden(formal: &mut FormalSpec, hidden: u32, defaults: &FormalDefaults, root: &Path) {
    let model = validate_model(formal, defaults, &[root.to_path_buf()]).expect("model compiles");
    formal.hidden = Some(hidden);
    formal.hidden_actions = model.declared_actions;
}

fn project(
    yaml: &str,
    step_output: Option<&Value>,
    probes: &BTreeMap<String, Value>,
    vars: &BTreeMap<String, String>,
    step_index: Option<usize>,
    step_name: Option<&str>,
) -> ProjectedObservation {
    let obs: ObserveSpec = serde_yaml::from_str(yaml).expect("parse ObserveSpec");
    // The values written here stand for what was read.
    let observed = project_observation(
        &obs,
        &ProjectionContext {
            step_output,
            probe_outputs: probes,
            vars,
            step_index,
            step_name,
        },
    )
    .expect("project observation");
    ProjectedObservation {
        read: None,
        ..observed
    }
}

#[test]
fn valid_projected_trace_with_rest_key_hidden_stutter_and_overrides_conforms() {
    let root = fixtures_root();
    let defaults = wallet_defaults();
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    // Override SPECIFICATION from .cfg with inline init + next, add extra invariant,
    // and override InitialBalance inline.
    formal.init = Some("Init".to_string());
    formal.next = Some("Next".to_string());
    formal.invariants = vec!["RefundOnlyOnce".to_string()];
    formal.constants.insert("InitialBalance".into(), json!(6));
    formal.hidden = Some(2);
    formal.hidden_actions = vec!["OpenAndDebit".to_string()];
    formal.stutter = Some(true);

    let vars = BTreeMap::from([("tx".to_string(), "t1".to_string())]);
    let empty_probes = BTreeMap::new();

    // Observation 1: initial state (600 cents / 100 = 6), REST_KEY on status & meta,
    // default "NONE" on empty SQL rows, omit_if_null on absent field.
    let init_probes = BTreeMap::from([
        ("wallet".to_string(), json!([{ "available_cents": "600" }])),
        ("tx".to_string(), json!([])),
    ]);
    let obs_init = project(
        r#"
state:
  available:
    from: probe.wallet.0.available_cents
    as: int
    divide_by: 100
  status:
    "{{tx}}":
      from: probe.tx.0.status
      default: "NONE"
    "...": 0
  debits:
    from: probe.tx.0.debits
    omit_if_null: true
  meta:
    flow: "PIX"
    "...": 0
"#,
        None,
        &init_probes,
        &vars,
        None,
        Some("initial"),
    );

    // Observation 2: stuttering snapshot (no action, unchanged state).
    let obs_stutter = project(
        r#"
state:
  available: 6
  status:
    t1: "NONE"
    "...": 0
"#,
        None,
        &empty_probes,
        &vars,
        Some(1),
        Some("check balance before debit"),
    );

    // Observation 3: skip OpenAndDebit (inferred via hidden=2) and observe Approve(t1)
    // with `map` translating DB status "PAID" -> "APPROVED".
    let step_body = json!({ "txStatus": "PAID", "walletCents": 400 });
    let obs_approve = project(
        r#"
action: Approve
params: ["{{tx}}"]
state:
  available:
    from: step.walletCents
    as: int
    divide_by: 100
  status:
    t1:
      from: step.txStatus
      map:
        PAID: APPROVED
    "...": 0
"#,
        Some(&step_body),
        &empty_probes,
        &vars,
        Some(2),
        Some("approve transfer"),
    );

    let report = check_formal_trace(
        &formal,
        &defaults,
        &[root],
        &[obs_init, obs_stutter, obs_approve],
    )
    .expect("formal check should load and run");

    assert_eq!(report.status, FormalStatus::Conforms);
    assert_eq!(report.verdict_effect(), VerdictEffect::Pass);
    assert_eq!(report.verdict_effect, VerdictEffect::Pass);
    assert_eq!(report.observations, 3);
    assert_eq!(report.matched, 3);
    assert!(report.candidates >= 1);
    assert!(report.diagnostics.is_none());

    // Behavior must contain: Init (obs 1) -> Stutter (obs 2) -> hidden OpenAndDebit -> Approve (obs 3).
    assert_eq!(report.behavior.len(), 4);
    assert_eq!(report.behavior[0].action, None);
    assert!(!report.behavior[0].stutter);
    assert_eq!(report.behavior[0].observation_index, Some(1));
    assert_eq!(report.behavior[0].step_name.as_deref(), Some("initial"));
    assert_eq!(report.behavior[0].state["available"], json!(6));

    assert!(report.behavior[1].stutter);
    assert_eq!(report.behavior[1].observation_index, Some(2));
    assert_eq!(report.behavior[1].step_index, Some(1));

    assert_eq!(report.behavior[2].action.as_deref(), Some("OpenAndDebit"));
    assert_eq!(report.behavior[2].observation_index, None); // inferred hidden step
    assert_eq!(report.behavior[2].step_index, None);

    assert_eq!(report.behavior[3].action.as_deref(), Some("Approve"));
    assert_eq!(report.behavior[3].observation_index, Some(3));
    assert_eq!(report.behavior[3].step_index, Some(2));
    assert_eq!(
        report.behavior[3].step_name.as_deref(),
        Some("approve transfer")
    );
    assert_eq!(report.behavior[3].state["available"], json!(4));

    assert!(report.behavior[2].inferred);
    assert_eq!(report.covered_actions, vec!["Approve"]);
    assert_eq!(report.inferred_actions, vec!["OpenAndDebit"]);
    assert_eq!(
        report.declared_actions,
        vec![
            "Approve",
            "Cancel",
            "DeadAction",
            "FailAndReverse",
            "OpenAndDebit",
            "Refund",
        ]
    );
}

/// Checks observations written as YAML, with up to `hidden` steps of `actions` unobserved.
fn check_wallet(hidden: u32, actions: &[&str], observations: &[&str]) -> FormalReport {
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.hidden = Some(hidden);
    formal.hidden_actions = actions.iter().map(|a| a.to_string()).collect();
    let observations: Vec<_> = observations
        .iter()
        .enumerate()
        .map(|(i, yaml)| {
            project(
                yaml,
                None,
                &BTreeMap::new(),
                &BTreeMap::new(),
                Some(i + 1),
                None,
            )
        })
        .collect();
    check_formal_trace(
        &formal,
        &wallet_defaults(),
        &[fixtures_root()],
        &observations,
    )
    .expect("check runs")
}

const WALLET_INIT_STATE: &str = r#"{ available: 5, status: { t1: "NONE", t2: "NONE" } }"#;
const WALLET_INIT: &str = r#"state: { available: 5, status: { t1: "NONE", t2: "NONE" } }"#;

/// The same, with who acts in the step of each observation.
fn check_wallet_by(hidden: u32, actions: &[&str], observations: &[(Actor, &str)]) -> FormalReport {
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.hidden = Some(hidden);
    formal.hidden_actions = actions.iter().map(|a| a.to_string()).collect();
    let (none, vars) = (BTreeMap::new(), BTreeMap::new());
    let trace: Vec<_> = observations
        .iter()
        .enumerate()
        .map(|(i, (actor, yaml))| ProjectedObservation {
            actors: vec![*actor],
            ..project(yaml, None, &none, &vars, Some(i + 1), None)
        })
        .collect();
    check_formal_trace(&formal, &wallet_defaults(), &[fixtures_root()], &trace).expect("check runs")
}

const OPENED: &str =
    r#"{ action: OpenAndDebit, params: [t1], state: { status: { t1: "PROCESSING", "...": 0 } } }"#;
const OPENED_AND_APPROVED: &str =
    r#"{ action: OpenAndDebit, params: [t1], state: { status: { t1: "APPROVED", "...": 0 } } }"#;
const APPROVED: &str =
    r#"{ action: Approve, params: [t1], state: { status: { t1: "APPROVED", "...": 0 } } }"#;

#[test]
fn an_internal_step_may_come_between_the_action_and_its_observation() {
    let trace = [WALLET_INIT, OPENED_AND_APPROVED];
    let listed = check_wallet(1, &["Approve"], &trace);
    assert_eq!(listed.status, FormalStatus::Conforms, "{}", listed.message);
    assert_eq!(listed.covered_actions, ["OpenAndDebit"]);
    assert_eq!(listed.inferred_actions, ["Approve"]);

    // Only a listed one, and only through states the model has.
    let status = |actions, trace: &[&str]| check_wallet(4, actions, trace).status;
    assert_eq!(status(&["Refund"], &trace), FormalStatus::Mismatch);
    let refunded = r#"{ action: OpenAndDebit, params: [t1], state: { status: { t1: "REFUNDED", "...": 0 } } }"#;
    assert_eq!(
        status(&["Approve"], &[WALLET_INIT, refunded]),
        FormalStatus::Mismatch
    );
    // The action itself still has to have happened.
    let idle =
        r#"{ action: OpenAndDebit, params: [t1], state: { status: { t1: "NONE", "...": 0 } } }"#;
    assert_eq!(
        status(&["Approve"], &[WALLET_INIT, idle]),
        FormalStatus::Mismatch
    );
}

#[test]
fn a_read_may_find_an_internal_action_already_done() {
    use Actor::{Reader, Service};
    let check = |by, last, actions: &[&str]| {
        let trace = [
            (Reader, WALLET_INIT),
            (Service, OPENED_AND_APPROVED),
            (by, last),
        ];
        check_wallet_by(2, actions, &trace)
    };
    let done = check(Reader, APPROVED, &["Approve"]);
    assert_eq!(done.status, FormalStatus::Conforms, "{}", done.message);
    assert_eq!(done.covered_actions, ["Approve", "OpenAndDebit"]);
    // A request for it is a second approval, and so is an action that is not internal.
    let again = check(Service, APPROVED, &["Approve"]);
    assert_eq!(again.status, FormalStatus::Mismatch);

    // The same when the read is written as a burst of one.
    let burst = APPROVED.replace(
        "action: Approve, params: [t1],",
        "burst: [{ action: Approve, params: [t1] }],",
    );
    assert_ne!(burst, APPROVED);
    let mut read = project(
        &burst,
        None,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some(3),
        None,
    );
    read.burst[0].as_mut().unwrap().happened = Some(true);
    read.actors = vec![Reader];
    let observe = |yaml, actor| ProjectedObservation {
        actors: vec![actor],
        ..project(yaml, None, &BTreeMap::new(), &BTreeMap::new(), None, None)
    };
    let trace = [
        observe(WALLET_INIT, Reader),
        observe(OPENED_AND_APPROVED, Service),
        read,
    ];
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    (formal.hidden, formal.hidden_actions) = (Some(2), vec!["Approve".to_string()]);
    let report =
        check_formal_trace(&formal, &wallet_defaults(), &[fixtures_root()], &trace).unwrap();
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
    assert_eq!(report.covered_actions, ["Approve", "OpenAndDebit"]);

    // It has to have happened: nothing approved `t1` here, nor `t2` above.
    let never =
        r#"{ action: Approve, params: [t1], state: { status: { t1: "PROCESSING", "...": 0 } } }"#;
    let trace = [(Reader, WALLET_INIT), (Service, OPENED), (Reader, never)];
    let report = check_wallet_by(2, &["Approve"], &trace);
    assert_eq!(report.status, FormalStatus::Mismatch);
    let other =
        r#"{ action: Approve, params: [t2], state: { status: { t1: "APPROVED", "...": 0 } } }"#;
    assert_eq!(
        check(Reader, other, &["Approve"]).status,
        FormalStatus::Mismatch
    );
}

/// Writes a model of one variable, `v`, from its `Init`, `Next` and actions, and points `formal` to it.
fn small_model(model: &str, formal: &mut FormalSpec, hidden: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let module = format!(
        "---- MODULE Small ----\nEXTENDS Integers\nVARIABLE v\n{model}\nSpec == Init /\\ [][Next]_v\n===="
    );
    std::fs::write(dir.path().join("Small.tla"), module).unwrap();
    std::fs::write(dir.path().join("Small.cfg"), "SPECIFICATION Spec\n").unwrap();
    formal.spec = "Small.tla".to_string();
    formal.cfg = None;
    formal.constants = BTreeMap::new();
    formal.invariants = Vec::new();
    formal.hidden = Some(if hidden.is_empty() { 0 } else { 4 });
    formal.hidden_actions = hidden.iter().map(|a| a.to_string()).collect();
    dir
}

/// Checks a trace against a model of one variable, `v`, written as its `Init`, `Next` and actions.
fn check_small(
    model: &str,
    hidden: &[&str],
    trace: &[(anabasis::spec::Actor, &str)],
) -> FormalReport {
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    let dir = small_model(model, &mut formal, hidden);
    let (none, vars) = (BTreeMap::new(), BTreeMap::new());
    let trace: Vec<_> = trace
        .iter()
        .enumerate()
        .map(|(i, (actor, yaml))| ProjectedObservation {
            actors: vec![*actor],
            ..project(yaml, None, &none, &vars, Some(i + 1), None)
        })
        .collect();
    check_formal_trace(
        &formal,
        &wallet_defaults(),
        &[dir.path().to_path_buf()],
        &trace,
    )
    .expect("check runs")
}

#[test]
fn an_action_that_an_internal_one_undid_unseen_is_not_covered() {
    use Actor::{Reader, Service};
    let lock = r#"Init == v = "free"
Lock == v = "free" /\ v' = "held"
Expire == v = "held" /\ v' = "free"
Next == Lock \/ Expire"#;
    let free = r#"state: { v: free }"#;
    let locked = r#"{ action: Lock, state: { v: free } }"#;
    // Nothing changed for whoever looks, whether the service was asked or only read.
    for (by, hidden) in [(Service, &["Expire"][..]), (Reader, &["Lock", "Expire"])] {
        let report = check_small(lock, hidden, &[(Reader, free), (by, locked)]);
        assert_eq!(
            report.status,
            FormalStatus::Conforms,
            "{by:?}: {}",
            report.message
        );
        assert!(
            report.covered_actions.is_empty(),
            "{by:?} {hidden:?}: {report:?}"
        );
        assert!(report.inferred_actions.contains(&"Lock".to_string()));
    }
    // A read that names it says that it saw it. The service may be right, so it is not accused.
    let report = check_small(lock, &["Expire"], &[(Reader, free), (Reader, locked)]);
    assert_eq!(report.status, FormalStatus::TraceError);
    assert_eq!(report.verdict_effect, VerdictEffect::Inconclusive);
    for way_out in ["observe.state a value that Lock changes", "hidden_actions"] {
        assert!(report.message.contains(way_out), "{}", report.message);
    }
    // Without `Expire` on the list it is a bug, and the hint names it though it comes after.
    let report = check_small(lock, &[], &[(Reader, free), (Service, locked)]);
    assert_eq!(report.status, FormalStatus::Mismatch);
    let hints = report.diagnostics.unwrap().hints.join("\n");
    assert!(hints.contains("if Expire had"), "{hints}");
}

#[test]
fn a_request_that_changed_nothing_is_not_covered_by_what_changed_next_to_it() {
    use Actor::{Reader, Service};
    // The service did nothing, and the checker needs an expiry it never saw, before the call.
    let renew = r#"Init == v = "active"
Expire == v = "active" /\ v' = "expired"
Renew == v = "expired" /\ v' = "active"
Next == Expire \/ Renew"#;
    let active = "{ action: Renew, state: { v: active } }";
    let report = check_small(
        renew,
        &["Expire"],
        &[(Reader, "state: { v: active }"), (Service, active)],
    );
    assert_eq!(report.status, FormalStatus::Conforms);
    assert_eq!(report.inferred_actions, ["Expire", "Renew"]);

    // Something else changed at the same time.
    let both = r#"Init == v = [lock |-> "free", status |-> "new"]
Lock == v.lock = "free" /\ v' = [v EXCEPT !.lock = "held"]
Expire == v.lock = "held" /\ v' = [v EXCEPT !.lock = "free"]
Approve == v.status = "new" /\ v' = [v EXCEPT !.status = "approved"]
Next == Lock \/ Expire \/ Approve"#;
    let start = "state: { v: { lock: free, status: new } }";
    let run = |lock: &str| {
        let after =
            format!("{{ action: Lock, state: {{ v: {{ lock: {lock}, status: approved }} }} }}");
        let report = check_small(
            both,
            &["Expire", "Approve"],
            &[(Reader, start), (Service, &after)],
        );
        assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
        report.covered_actions
    };
    assert!(run("free").is_empty());
    assert_eq!(run("held"), ["Lock"]);
}

#[test]
fn an_observation_without_an_action_is_no_step() {
    let opened = r#"{ action: OpenAndDebit, params: [t1], state: { available: 3 } }"#;
    let state = |s: &str| format!("state: {{ status: {{ t1: {s}, \"...\": 0 }} }}");
    let check = |hidden: &[&str], then: &str| {
        check_wallet(hidden.len() as u32, hidden, &[WALLET_INIT, opened, then])
    };
    // Nothing happened, and nothing is assumed: the refund of the next step has no approval.
    let still = check(&[], &state("PROCESSING"));
    assert_eq!(still.status, FormalStatus::Conforms, "{}", still.message);
    assert!(still.behavior.last().unwrap().stutter);
    let refund = r#"{ action: Refund, params: [t1] }"#;
    for quiet in ["state: { available: 3 }", "state: {}"] {
        let trace = [WALLET_INIT, opened, quiet, refund];
        assert_eq!(
            check_wallet(0, &[], &trace).status,
            FormalStatus::Mismatch,
            "{quiet}"
        );
    }

    // Something did happen: the message names it, and what to do.
    let report = check(&[], &state("APPROVED"));
    assert_eq!(report.status, FormalStatus::Mismatch);
    for part in [
        "Approve(t1) would explain them",
        "observe.action",
        "hidden_actions",
    ] {
        assert!(report.message.contains(part), "{}", report.message);
    }
    // Two steps away, the hint has both.
    let report = check(&[], &state("REFUNDED"));
    let hints = report.diagnostics.unwrap().hints.join("\n");
    assert!(hints.contains("if Approve(t1), Refund(t1) had"), "{hints}");

    // A listed action explains it, as an inferred step, which is not coverage.
    let report = check(&["Approve"], &state("APPROVED"));
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
    assert_eq!(report.covered_actions, ["OpenAndDebit"]);
    assert_eq!(report.inferred_actions, ["Approve"]);

    // With `stutter: false` something has to have happened.
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.stutter = Some(false);
    (formal.hidden, formal.hidden_actions) = (Some(1), vec!["Approve".to_string()]);
    let status = |last: &str| {
        let (none, vars) = (BTreeMap::new(), BTreeMap::new());
        let read = |yaml| project(yaml, None, &none, &vars, None, None);
        let trace = [read(WALLET_INIT), read(opened), read(last)];
        let roots = [fixtures_root()];
        check_formal_trace(&formal, &wallet_defaults(), &roots, &trace)
            .unwrap()
            .status
    };
    assert_eq!(status(&state("APPROVED")), FormalStatus::Conforms);
    assert_eq!(status(&state("PROCESSING")), FormalStatus::Mismatch);
}

#[test]
fn a_read_has_to_show_an_action_that_is_not_internal() {
    use Actor::{Reader, Service};
    let quiet = r#"{ action: Approve, params: [t1], state: { available: 3 } }"#;
    let opened = r#"{ action: OpenAndDebit, params: [t1], state: { available: 3 } }"#;
    let check = |hidden: &[&str], last| {
        let trace = [(Reader, WALLET_INIT), (Service, opened), (Reader, last)];
        check_wallet_by(1, hidden, &trace)
    };
    for unseen in [quiet, r#"{ action: Approve, params: [t1] }"#] {
        let report = check(&["Refund"], unseen);
        assert_eq!(report.status, FormalStatus::TraceError, "{unseen}");
        assert!(
            report.message.contains("names Approve(t1)"),
            "{}",
            report.message
        );
        assert_eq!(report.diagnostics.unwrap().step_index, Some(3));
        assert_eq!(check(&["Approve"], unseen).status, FormalStatus::Conforms);
    }
    // A value read for the first time shows it too, and so does one that changed.
    let seen = check(&["Refund"], APPROVED);
    assert_eq!(seen.status, FormalStatus::Conforms, "{}", seen.message);
    assert_eq!(seen.covered_actions, ["Approve", "OpenAndDebit"]);
    // The answer to a request says it.
    let trace = [(Reader, WALLET_INIT), (Service, opened), (Service, quiet)];
    let asked = check_wallet_by(0, &[], &trace);
    assert_eq!(asked.covered_actions, ["Approve", "OpenAndDebit"]);
}

#[test]
fn an_answer_that_does_not_tell_covers_only_what_is_seen() {
    let seen = r#"{ available: 1, status: { t1: "PROCESSING", t2: "PROCESSING" } }"#;
    let report = open_both([None, Some(true)], &[], seen);
    assert_eq!(report.covered_actions, ["OpenAndDebit"]);
    // A 500, and then a refund that needs the approval it may have been.
    let trace = [
        WALLET_INIT,
        r#"{ action: OpenAndDebit, params: [t1], state: { available: 3 } }"#,
        "{ burst: [{ action: Approve, params: [t1] }], state: { available: 3 } }",
        r#"{ action: Refund, params: [t1] }"#,
    ];
    let report = check_wallet(0, &[], &trace);
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
    assert_eq!(report.covered_actions, ["OpenAndDebit", "Refund"]);
    assert_eq!(report.inferred_actions, ["Approve"]);

    // Next to it, one that was refused says nothing for it, whatever the parameters.
    let observe = |yaml: &str| project(yaml, None, &BTreeMap::new(), &BTreeMap::new(), None, None);
    for refused in ["t1", "t2"] {
        let mut both = observe(&format!(
            "{{ burst: [{{ action: Approve, params: [{refused}] }}, {{ action: Approve, params: [t1] }}], state: {{ available: 3 }} }}"
        ));
        both.burst[0].as_mut().unwrap().happened = Some(false);
        let trace = [
            observe(trace[0]),
            observe(trace[1]),
            both,
            observe(trace[3]),
        ];
        let formal = wallet_formal_spec(FormalMode::Strict);
        let report =
            check_formal_trace(&formal, &wallet_defaults(), &[fixtures_root()], &trace).unwrap();
        assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
        assert_eq!(report.inferred_actions, ["Approve"], "{refused}");
    }
}

/// Of two approvals that nobody saw, each read finds its own.
#[test]
fn a_read_finds_the_step_with_its_parameters() {
    use Actor::{Reader, Service};
    let open = |tx| {
        format!(
            "{{ action: OpenAndDebit, params: [{tx}], state: {{ status: {{ {tx}: PROCESSING, \"...\": 0 }} }} }}"
        )
    };
    let approved = |tx| {
        format!(
            "{{ action: Approve, params: [{tx}], state: {{ status: {{ {tx}: APPROVED, \"...\": 0 }} }} }}"
        )
    };
    for tx in ["t1", "t2"] {
        let trace = [
            (Reader, WALLET_INIT.to_string()),
            (Service, open("t1")),
            (Service, open("t2")),
            (
                Reader,
                "state: { status: { t1: APPROVED, t2: APPROVED } }".to_string(),
            ),
            (Reader, approved(tx)),
        ];
        let trace: Vec<_> = trace.iter().map(|(by, o)| (*by, o.as_str())).collect();
        let report = check_wallet_by(2, &["Approve"], &trace);
        assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
        let mut seen = report
            .behavior
            .iter()
            .filter(|s| s.observation_index == Some(5));
        let label = seen.find_map(|s| s.action_label.clone());
        assert_eq!(label, Some(format!("Approve({tx})")));
    }
}

/// A constant of the spec shows nothing. A variable that a step saved was read.
#[test]
fn only_what_was_read_shows_an_action() {
    use Actor::{Reader, Service};
    let vars = [("seen", "APPROVED"), ("tx", "t1")];
    let vars = BTreeMap::from(vars.map(|(name, value)| (name.to_string(), value.to_string())));
    let probes = BTreeMap::from([("w".to_string(), json!({ "t1": "APPROVED", "available": 3 }))]);
    let check = |state: &str| {
        let read = |actor, yaml: &str| {
            let observe: ObserveSpec = serde_yaml::from_str(yaml).unwrap();
            let context = ProjectionContext {
                step_output: None,
                probe_outputs: &probes,
                vars: &vars,
                step_index: None,
                step_name: None,
            };
            let observed = project_observation(&observe, &context).unwrap();
            ProjectedObservation {
                actors: vec![actor],
                ..observed
            }
        };
        let approved = format!("{{ action: Approve, params: [t1], state: {state} }}");
        let trace = [
            read(Reader, WALLET_INIT),
            read(Service, OPENED),
            read(Reader, &approved),
        ];
        let formal = wallet_formal_spec(FormalMode::Strict);
        let roots = [fixtures_root()];
        let report = check_formal_trace(&formal, &wallet_defaults(), &roots, &trace).unwrap();
        (
            report.status,
            report.covered_actions.contains(&"Approve".to_string()),
        )
    };
    let seen = (FormalStatus::Conforms, true);
    assert_eq!(
        check(r#"{ status: { t1: { from: probe.w.t1 }, "...": 0 } }"#),
        seen
    );
    assert_eq!(check(r#"{ status: { t1: "{{seen}}", "...": 0 } }"#), seen);
    let mixed = r#"{ available: { from: probe.w.available }, status: { t1: APPROVED, "...": 0 } }"#;
    let keyed = r#"{ status: { "{{tx}}": APPROVED, "...": 0 } }"#;
    for written in [r#"{ status: { t1: APPROVED, "...": 0 } }"#, mixed, keyed] {
        assert_eq!(check(written).0, FormalStatus::TraceError, "{written}");
    }
}

#[test]
fn an_observation_says_every_parameter_of_its_action() {
    let model = "Init == v = 0\nSet(a, b) == v = 0 /\\ v' = a * 10 + b\nReset == v' = 0\nNext == Reset \\/ \\E a \\in 1..2, b \\in 1..2 : Set(a, b)";
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    let dir = small_model(model, &mut formal, &[]);
    let roots = [dir.path().to_path_buf()];
    let validate = |observe: &str| {
        let yaml = format!(
            "id: x\ntitle: x\nsource: x\nformal: {{ spec: Small.tla, probes: {{ s: {{ type: http, service: api, path: /s }} }} }}\nsteps:\n  - {{ type: http, name: first, service: api, method: POST, path: /a, expect: {{ status: 200 }}, observe: {observe} }}\n"
        );
        let spec = anabasis::spec::ReproductionSpec::parse_str(&yaml).unwrap();
        let checked = anabasis::formal::validate_spec_model(&spec, &wallet_defaults(), &roots);
        checked.unwrap().map_err(|e| e.message)
    };
    for good in [
        "{ action: Set, params: [1, 2] }",
        "{ action: Set, params: { a: 1, b: 2 } }",
        "{ action: Set, params: [{ from: probe.s.a }, 2] }",
        "{ action: Set, params: { a: { from: probe.s.a }, b: 2 } }",
        "{ action: Set, params: { from: probe.s.both } }",
        "{ action: Reset }",
        "{ burst: [{ action: Set, params: [1, { from: probe.s.b }] }] }",
        "{ burst: [null] , state: { v: { from: probe.s.v } } }",
    ] {
        validate(good).unwrap_or_else(|e| panic!("{good}: {e}"));
    }
    for (bad, why) in [
        ("{ action: Set }", "(a, b), and this gives none"),
        ("{ action: Set, params: [1] }", "(a, b), and this gives 1"),
        ("{ action: Set, params: { b: 2 } }", "this leaves out a"),
        ("{ burst: [{ action: Set }] }", "request 1: Set has"),
        ("{ action: Set, params: [1, 3] }", "no step of Set"),
        (
            "{ action: Set, params: { a: 1, b: 2, c: 3 } }",
            "\"c\" is not a parameter",
        ),
        ("{ action: Reset, params: [1] }", "has no parameters"),
        ("{ action: Sett }", "\"Sett\" is not an action"),
    ] {
        let error = validate(bad).unwrap_err();
        assert!(
            error.starts_with("step 'first'") && error.contains(why),
            "{bad}: {error}"
        );
    }
    let error = validate("{ action: Set }").unwrap_err();
    assert!(error.contains("params: [<a>, <b>]"), "{error}");
    assert!(
        error.contains("params: [{ from: probe.<name>.<path> }]"),
        "{error}"
    );

    // What a probe gives is what the checker gets, in an action and in a burst.
    let winner = BTreeMap::from([("s".to_string(), serde_json::json!({ "a": 2, "v": 21 }))]);
    let run = |observe: &str| {
        let observed = project(observe, None, &winner, &BTreeMap::new(), Some(1), None);
        check_formal_trace(&formal, &wallet_defaults(), &roots, &[observed])
    };
    for (params, status) in [
        ("[{ from: probe.s.a }, 1]", FormalStatus::Conforms),
        ("[1, { from: probe.s.a }]", FormalStatus::Mismatch),
    ] {
        for observe in [
            format!("{{ action: Set, params: {params}, state: {{ v: {{ from: probe.s.v }} }} }}"),
            format!(
                "{{ burst: [{{ action: Set, params: {params} }}], state: {{ v: {{ from: probe.s.v }} }} }}"
            ),
        ] {
            assert_eq!(run(&observe).unwrap().status, status, "{observe}");
        }
    }
    // A run refuses what `validate` was not asked about.
    let error = run("{ action: Set, state: { v: 21 } }").unwrap_err();
    assert_eq!(error.kind, FormalLoadErrorKind::ObservedParams);
}

/// What the consumer of a queue finished is read later, whatever else is on the list.
#[test]
fn a_longer_list_does_not_undo_what_already_happened() {
    use Actor::{Reader, Service};
    let job = r#"Init == v = [pc |-> "idle", done |-> FALSE, manual |-> 0]
Webhook == v.pc = "idle" /\ v' = [v EXCEPT !.pc = "run"]
Finish == v.pc = "run" /\ v' = [v EXCEPT !.pc = "end", !.done = TRUE]
Manual == v.manual = 0 /\ v' = [v EXCEPT !.manual = 1, !.done = TRUE]
Next == Webhook \/ Finish \/ Manual"#;
    let done = |action: &str| {
        format!("{{ action: {action}, state: {{ v: {{ done: true, \"...\": 0 }} }} }}")
    };
    let (webhook, finish, manual) = (done("Webhook"), done("Finish"), done("Manual"));
    for hidden in [&["Finish"][..], &["Finish", "Manual"]] {
        let trace = [
            (Service, &*webhook),
            (Reader, &*finish),
            (Service, &*manual),
        ];
        let report = check_small(job, hidden, &trace);
        assert_eq!(
            report.status,
            FormalStatus::Conforms,
            "{hidden:?}: {}",
            report.message
        );
    }
    // It happened once, so two reads cannot each have seen one.
    let twice = [(Service, &*webhook), (Reader, &*finish), (Reader, &*finish)];
    let report = check_small(job, &["Finish"], &twice);
    assert_eq!(report.status, FormalStatus::Mismatch);
}

/// More names in `hidden_actions`, or a larger `hidden`, only add ways to explain a trace.
#[test]
fn a_longer_list_never_makes_a_trace_fail() {
    use Actor::{Reader, Service};
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n) as usize
    };
    let actions = ["A", "B", "C"];
    let (mut conforming, mut earlier) = (0, 0);
    for case in 0..300 {
        // Each action takes one of the steps of a job, or uses something that is there once. Some
        // raise a flag, one takes it down, and only the flag is read.
        let steps: Vec<[usize; 5]> = (0..3)
            .map(|_| match below(4) {
                0 => [0, 0, 1, 2, below(2)],
                1 => [0, 1, 2, 2, 1],
                2 => [1, 0, 1, 2, 1],
                _ => [2, 1, 0, 1, below(2)],
            })
            .collect();
        let definition = |(name, step): (&&str, &[usize; 5])| {
            let [var, when, then, other, value] = step;
            let sets = if *value == 1 {
                format!(", ![{}] = 1", other + 1)
            } else {
                String::new()
            };
            let var = var + 1;
            format!("{name} == v[{var}] = {when} /\\ v' = [v EXCEPT ![{var}] = {then}{sets}]")
        };
        let definitions: Vec<String> = actions.iter().zip(&steps).map(definition).collect();
        let model = format!(
            "Init == v = <<0, 0, 0>>\n{}\nNext == A \\/ B \\/ C",
            definitions.join("\n")
        );
        // A walk of the model. The service does some of it unobserved, maybe before the observation of
        // the step before, and a read names it later.
        let mut walk: Vec<(usize, usize, bool)> = Vec::new();
        let mut at = [0; 3];
        for _ in 0..6 {
            let can: Vec<usize> = (0..3).filter(|&a| at[steps[a][0]] == steps[a][1]).collect();
            if can.is_empty() {
                break;
            }
            let action = can[below(can.len() as u64)];
            let [var, _, then, other, value] = steps[action];
            at[var] = then;
            at[other] = at[other].max(value);
            walk.push((action, at[2], below(3) == 0));
        }
        let mut trace: Vec<(Actor, String)> = Vec::new();
        let mut unseen: Vec<usize> = Vec::new();
        for (i, &(action, _, hidden)) in walk.iter().enumerate() {
            if hidden {
                unseen.push(action);
            }
            let after = walk[i + 1..].iter().take_while(|w| w.2).count();
            let flag = walk[i + below(after as u64 + 1)].1;
            let state = match below(4) {
                0 => "state: { v: { \"...\": 0 } }".to_string(),
                _ => format!("state: {{ v: {{ \"3\": {flag}, \"...\": 0 }} }}"),
            };
            let named = |a: usize| format!("{{ action: {}, {state} }}", actions[a]);
            if !hidden {
                trace.push((Service, named(action)));
            } else if below(3) == 0 {
                trace.push((Reader, format!("{{ {state} }}")));
            }
            if !unseen.is_empty() && below(2) == 0 {
                trace.push((Reader, named(unseen.remove(0))));
            }
        }
        if trace.is_empty() {
            continue;
        }
        let mut formal = wallet_formal_spec(FormalMode::Strict);
        let dir = small_model(&model, &mut formal, &[]);
        let roots = [dir.path().to_path_buf()];
        let (none, vars) = (BTreeMap::new(), BTreeMap::new());
        let steps = trace.iter().enumerate();
        let observed: Vec<_> = steps
            .map(|(i, (actor, yaml))| ProjectedObservation {
                actors: vec![*actor],
                ..project(yaml, None, &none, &vars, Some(i + 1), None)
            })
            .collect();
        let mut conforms: Vec<(u32, usize, bool)> = Vec::new();
        for hidden in 0..4 {
            for list in 1..8 {
                let names = (0..3).filter(|a| list & (1 << a) != 0);
                formal.hidden = Some(hidden);
                formal.hidden_actions = names.map(|a| actions[a].to_string()).collect();
                let report =
                    check_formal_trace(&formal, &wallet_defaults(), &roots, &observed).unwrap();
                let ok = report.status == FormalStatus::Conforms;
                conforms.push((hidden, list, ok));
            }
        }
        for &(h, l, ok) in &conforms {
            for &(more, longer, still) in &conforms {
                assert!(
                    !ok || still || more < h || l & !longer != 0,
                    "case {case}: conforms with hidden {h} and list {l:03b}, not with {more} and {longer:03b}\n{model}\n{trace:#?}"
                );
            }
        }
        conforming += usize::from(conforms.iter().any(|c| c.2));
        earlier += usize::from(conforms.iter().any(|c| c.2) && conforms.iter().any(|c| !c.2));
    }
    // (the cases say something: many conform, and many only with a longer list)
    assert!(conforming > 20 && earlier > 10, "{conforming} {earlier}");
}

/// `Pay` was refused in each trace, by a service that says nothing about why.
#[test]
fn a_refusal_needs_a_state_that_disables_the_call() {
    let model = r#"Init == v = "open"
Pay == v = "open" /\ v' = "paid"
Expire == v = "open" /\ v' = "expired"
Renew == v = "expired" /\ v' = "open"
Close == v = "expired" /\ v' = "closed"
Next == Pay \/ Expire \/ Renew \/ Close"#;
    let refused = |hidden: &[&str], after: &str| {
        let mut formal = wallet_formal_spec(FormalMode::Strict);
        let dir = small_model(model, &mut formal, hidden);
        let burst = "burst: [{ action: Pay, refused_when_disabled: true }]";
        let spec: ObserveSpec =
            serde_yaml::from_str(&format!("{{ {burst}, state: {{ v: {after} }} }}")).unwrap();
        let (none, vars) = (BTreeMap::new(), BTreeMap::new());
        let start = project("state: { v: open }", None, &none, &vars, Some(1), None);
        let mut pay = project(
            &serde_yaml::to_string(&spec).unwrap(),
            None,
            &none,
            &vars,
            Some(2),
            None,
        );
        let entry = pay.burst[0].as_mut().unwrap();
        (entry.happened, entry.answer) = (Some(false), Some((1, 409)));
        check_formal_trace(
            &formal,
            &wallet_defaults(),
            &[dir.path().to_path_buf()],
            &[start, pay],
        )
        .unwrap()
    };
    // It expired before the request, whatever came later.
    for (hidden, after) in [
        (&["Expire"][..], "expired"),
        (&["Expire", "Close"], "closed"),
        (&["Expire", "Renew"], "open"),
    ] {
        let report = refused(hidden, after);
        assert_eq!(
            report.status,
            FormalStatus::Conforms,
            "{after}: {}",
            report.message
        );
    }
    // Nothing that may have happened explains it.
    for hidden in [&[][..], &["Expire"], &["Renew", "Close"]] {
        let report = refused(hidden, "open");
        assert_eq!(report.status, FormalStatus::Mismatch, "{hidden:?}");
        assert!(
            report
                .message
                .contains("Pay answered 409, but the spec allows it"),
            "{}",
            report.message
        );
    }
}

#[test]
fn refusals_that_exclude_each_other_are_all_named() {
    let model = r#"Init == v = "open"
A == v \in {"open", "b"} /\ v' = "done"
B == v \in {"open", "a"} /\ v' = "done"
StopA == v = "open" /\ v' = "a"
StopB == v = "open" /\ v' = "b"
Next == A \/ B \/ StopA \/ StopB"#;
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    let dir = small_model(model, &mut formal, &["StopA", "StopB"]);
    let (none, vars) = (BTreeMap::new(), BTreeMap::new());
    let start = project("state: { v: open }", None, &none, &vars, Some(1), None);
    let both = "burst: [{ action: A, refused_when_disabled: true }, { action: B, refused_when_disabled: true }]";
    let mut burst = project(both, None, &none, &vars, Some(2), None);
    for (i, entry) in burst.burst.iter_mut().flatten().enumerate() {
        (entry.happened, entry.answer) = (Some(false), Some((i + 1, 409)));
    }
    let roots = [dir.path().to_path_buf()];
    let report = check_formal_trace(&formal, &wallet_defaults(), &roots, &[start, burst]).unwrap();
    assert_eq!(report.status, FormalStatus::Mismatch);
    assert!(
        report.message.contains("A, B were all refused"),
        "{}",
        report.message
    );
}

#[test]
fn a_key_that_is_gone_from_a_whole_map_was_seen_to_go() {
    use Actor::Reader;
    let model = r#"Init == v = [k \in {"a", "b"} |-> 1]
Del == "b" \in DOMAIN v /\ v' = [k \in {"a"} |-> v[k]]
Next == Del"#;
    let covered = |state: &str| {
        let del = format!("{{ action: Del, state: {{ v: {state} }} }}");
        let trace = [
            (Reader, "state: { v: { a: 1, b: 1 } }"),
            (Reader, del.as_str()),
        ];
        check_small(model, &[], &trace).covered_actions.len()
    };
    assert_eq!(covered("{ a: 1 }"), 1);
    assert_eq!(covered(r#"{ a: 1, "...": 0 }"#), 0);
}

#[test]
fn an_internal_action_counts_when_some_read_shows_what_it_did() {
    use Actor::{Reader, Service};
    let order = r#"Init == v = "none"
Open == v = "none" /\ v' = "pending"
Approve == v = "pending" /\ v' = "approved"
Cancel == v \in {"pending", "approved"} /\ v' = "cancelled"
Next == Open \/ Approve \/ Cancel"#;
    let run = |trace: &[(Actor, &str)]| {
        let report = check_small(order, &["Approve"], trace);
        assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
        report.covered_actions
    };
    let (new, open) = (
        "state: { v: none }",
        "{ action: Open, state: { v: pending } }",
    );
    // It may have come between the two requests, but no read shows it.
    let (cancel, late) = (
        "{ action: Cancel, state: { v: cancelled } }",
        "{ action: Approve, state: { v: cancelled } }",
    );
    let unseen = run(&[
        (Reader, new),
        (Service, open),
        (Service, cancel),
        (Reader, late),
    ]);
    assert_eq!(unseen, ["Cancel", "Open"]);
    // A snapshot that names no action saw it first.
    let (snapshot, wait) = (
        "state: { v: approved }",
        "{ action: Approve, state: { v: approved } }",
    );
    let seen = run(&[
        (Reader, new),
        (Service, open),
        (Reader, snapshot),
        (Reader, wait),
    ]);
    assert_eq!(seen, ["Approve", "Open"]);
    // Only the read that names it reads the value it changed.
    let seen = run(&[(Reader, new), (Service, "{ action: Open }"), (Reader, wait)]);
    assert_eq!(seen, ["Approve", "Open"]);
}

#[test]
fn a_change_where_nothing_was_read_shows_nothing() {
    use Actor::Reader;
    let model = "Init == v = [i \\in 1..2 |-> 0]\nSecond == v[2] = 0 /\\ v' = [v EXCEPT ![2] = 1]\nNext == Second";
    let start = "state: { v: [0, 0] }";
    let check = |hidden: &[&str], state: &str| {
        let second = format!("{{ action: Second, state: {{ v: {state} }} }}");
        let report = check_small(model, hidden, &[(Reader, start), (Reader, &second)]);
        (report.status, report.covered_actions.len())
    };
    let elsewhere = r#"{ "1": 0, "...": 0 }"#;
    assert_eq!(check(&["Second"], elsewhere), (FormalStatus::Conforms, 0));
    assert_eq!(check(&[], elsewhere).0, FormalStatus::TraceError);
    for shown in [r#"{ "2": 1, "...": 0 }"#, "[0, 1]"] {
        assert_eq!(check(&[], shown), (FormalStatus::Conforms, 1), "{shown}");
    }
}

#[test]
fn an_action_counts_only_when_the_service_was_seen_to_do_it() {
    use Actor::{Reader, Service, Test};
    let approve = |by, hidden: &[&str], state| {
        let approved = format!("{{ action: Approve, params: [t1], state: {state} }}");
        let trace = [
            (Reader, WALLET_INIT),
            (Service, OPENED),
            (by, approved.as_str()),
        ];
        let report = check_wallet_by(hidden.len() as u32, hidden, &trace);
        assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
        report
    };
    let seen = r#"{ status: { t1: "APPROVED", "...": 0 } }"#;
    // Opening is what takes the money: the balance is the same before and after the approval.
    let blind = "{ available: 3 }";

    for (by, state) in [(Service, seen), (Service, blind), (Reader, seen)] {
        let report = approve(by, &[], state);
        assert_eq!(
            report.covered_actions,
            ["Approve", "OpenAndDebit"],
            "{by:?} {state}"
        );
    }
    let report = approve(Reader, &["Approve"], blind);
    assert_eq!(report.covered_actions, ["OpenAndDebit"]);
    assert_eq!(report.inferred_actions, ["Approve"]);

    let report = approve(Test, &[], seen);
    assert_eq!(report.covered_actions, ["OpenAndDebit"]);
    assert_eq!(report.simulated_actions, ["Approve"]);
    let run = SuiteFormalRun {
        spec_id: "simulated".to_string(),
        report,
    };
    let formal = wallet_formal_spec(FormalMode::Strict);
    let budget = WitnessBudget::default();
    let roots = [fixtures_root()];
    let coverage =
        compute_model_coverage(&formal, &wallet_defaults(), &roots, &[run], budget).unwrap();
    assert_eq!(coverage.simulated_actions[0].action, "Approve");
    assert_eq!(coverage.covered_actions.len(), 1);
    assert_eq!(coverage.coverage_pct.round(), 17.0); // 1 of 6
    let mut uncovered = coverage.uncovered_actions.iter();
    assert!(uncovered.any(|u| u.action == "Approve"));
}

#[test]
fn an_unobserved_step_is_only_ever_a_listed_action() {
    let trace = [
        WALLET_INIT,
        r#"{ action: OpenAndDebit, params: [t1], state: { status: { t1: "PROCESSING", "...": 0 } } }"#,
        r#"{ action: Refund, params: [t1], state: { status: { t1: "REFUNDED", "...": 0 } } }"#,
    ];
    let listed = check_wallet(1, &["Approve"], &trace);
    assert_eq!(listed.status, FormalStatus::Conforms, "{}", listed.message);
    assert_eq!(listed.covered_actions, ["OpenAndDebit", "Refund"]);
    assert_eq!(listed.inferred_actions, ["Approve"]);

    let others = ["OpenAndDebit", "FailAndReverse", "Refund", "Cancel"];
    let unlisted = check_wallet(4, &others, &trace);
    assert_eq!(unlisted.status, FormalStatus::Mismatch);
    let mut steps = unlisted.behavior.iter();
    assert!(steps.all(|s| s.action.as_deref() != Some("Approve")));
    // The hint names the action that is missing, instead of proposing more hidden steps.
    let hints = unlisted.diagnostics.unwrap().hints.join("\n");
    assert!(hints.contains("if Approve(t1) had happened"), "{hints}");
}

#[test]
fn a_step_before_the_first_observation_is_inferred_too() {
    let opened = [r#"state: { status: { t1: "PROCESSING", "...": 0 } }"#];
    let listed = check_wallet(1, &["OpenAndDebit"], &opened);
    assert_eq!(listed.status, FormalStatus::Conforms, "{}", listed.message);
    assert!(listed.covered_actions.is_empty());
    assert_eq!(listed.inferred_actions, ["OpenAndDebit"]);

    let unlisted = check_wallet(1, &["Approve"], &opened);
    assert_eq!(unlisted.status, FormalStatus::Mismatch);
}

#[test]
fn a_burst_allows_each_of_its_actions_once_and_only_in_its_step() {
    let burst = |a: &str, b: &str, state: &str| {
        format!(
            "{{ burst: [{{ action: OpenAndDebit, params: [{a}] }}, {{ action: OpenAndDebit, params: [{b}] }}], state: {state} }}"
        )
    };
    let both = r#"{ available: 1, status: { t1: "PROCESSING", t2: "PROCESSING" } }"#;
    let only_t2 = r#"{ available: 3, status: { t1: "NONE", t2: "PROCESSING" } }"#;
    let status = |trace: &[&str]| check_wallet(0, &[], trace).status;

    let report = check_wallet(0, &[], &[WALLET_INIT, &burst("t1", "t2", both)]);
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
    assert_eq!(report.behavior.len(), 3);
    assert_eq!(report.covered_actions, ["OpenAndDebit"]);
    assert!(report.inferred_actions.is_empty());
    // A subset, none of them, and a burst as the first observation.
    let conforms = FormalStatus::Conforms;
    assert_eq!(
        status(&[WALLET_INIT, &burst("t1", "t2", only_t2)]),
        conforms
    );
    let none = WALLET_INIT.trim_start_matches("state: ");
    assert_eq!(status(&[WALLET_INIT, &burst("t1", "t2", none)]), conforms);
    assert_eq!(status(&[&burst("t1", "t2", both)]), conforms);

    // Not an action of the burst.
    let mismatch = FormalStatus::Mismatch;
    assert_eq!(status(&[WALLET_INIT, &burst("t1", "t1", both)]), mismatch);
    let approved = r#"{ status: { t1: "APPROVED", "...": 0 } }"#;
    assert_eq!(
        status(&[WALLET_INIT, &burst("t1", "t2", approved)]),
        mismatch
    );
    // The steps after the burst get no extra steps from it.
    let refund = r#"{ action: Refund, params: [t1] }"#;
    let trace = [WALLET_INIT, &burst("t1", "t2", both), refund];
    assert_eq!(status(&trace), mismatch);
    let approve_t2 = r#"{ action: Approve, params: [t2] }"#;
    let trace = [WALLET_INIT, &burst("t1", "t1", none), approve_t2];
    assert_eq!(status(&trace), mismatch);
}

#[test]
fn a_burst_needs_no_state_or_initial_observation() {
    let open_t1 = "burst: [{ action: OpenAndDebit, params: [t1] }]";
    let approve =
        r#"{ action: Approve, params: [t1], state: { status: { t1: "APPROVED", "...": 0 } } }"#;
    // Without a state, the next observation tells what the burst did.
    let report = check_wallet(0, &[], &[open_t1, approve]);
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
    assert_eq!(report.observations, 2);
    // No answer and no value says that it did, though the approval needs it.
    assert_eq!(report.covered_actions, ["Approve"]);
    assert_eq!(report.inferred_actions, ["OpenAndDebit"]);

    // An action that happened has to show, first observation or not; one that was refused does
    // not, whatever `stutter` says.
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.stutter = Some(false);
    let mut no_effect = project(
        &format!("{{ {open_t1}, {WALLET_INIT} }}"),
        None,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some(1),
        None,
    );
    let init = project(
        WALLET_INIT,
        None,
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        None,
    );
    for (happened, status) in [
        (true, FormalStatus::Mismatch),
        (false, FormalStatus::Conforms),
    ] {
        let entry = no_effect.burst[0].as_mut().unwrap();
        entry.happened = Some(happened);
        entry.answer = Some((1, if happened { 200 } else { 409 }));
        for trace in [
            vec![no_effect.clone()],
            vec![init.clone(), no_effect.clone()],
        ] {
            let report =
                check_formal_trace(&formal, &wallet_defaults(), &[fixtures_root()], &trace)
                    .unwrap();
            assert_eq!(report.status, status, "{}", report.message);
            if happened {
                let wrong = "request 1 answered 200, but its action OpenAndDebit(t1) did not take";
                assert!(report.message.contains(wrong), "{}", report.message);
            }
        }
    }
}

/// `WALLET_INIT`, then `OpenAndDebit(t1)` and `OpenAndDebit(t2)` at once with these answers.
/// `None` for an answer that does not tell whether the action happened.
fn open_both(answers: [Option<bool>; 2], hidden: &[&str], state: &str) -> FormalReport {
    let observe = |yaml: &str| {
        let none = (&BTreeMap::new(), &BTreeMap::new());
        project(yaml, None, none.0, none.1, None, None)
    };
    let mut burst = observe(&format!(
        "{{ burst: [{{ action: OpenAndDebit, params: [t1] }}, {{ action: OpenAndDebit, params: [t2] }}], state: {state} }}"
    ));
    for (i, happened) in answers.into_iter().enumerate() {
        let entry = burst.burst[i].as_mut().unwrap();
        entry.happened = happened;
        entry.answer = Some((i + 1, if happened == Some(false) { 409 } else { 200 }));
    }
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.hidden = Some(hidden.len() as u32);
    formal.hidden_actions = hidden.iter().map(|a| a.to_string()).collect();
    let trace = [observe(WALLET_INIT), burst];
    check_formal_trace(&formal, &wallet_defaults(), &[fixtures_root()], &trace).unwrap()
}

#[test]
fn a_burst_agrees_with_the_answer_to_each_request() {
    let (yes, no) = (Some(true), Some(false));
    let both = r#"{ available: 1, status: { t1: "PROCESSING", t2: "PROCESSING" } }"#;
    let only_t1 = r#"{ available: 3, status: { t1: "PROCESSING", t2: "NONE" } }"#;
    let none = WALLET_INIT_STATE;
    for (answers, state) in [
        ([yes, yes], both),
        ([yes, no], only_t1),
        ([no, no], none),
        ([yes, None], both),
        ([yes, None], only_t1),
        ([None, None], none),
    ] {
        let report = open_both(answers, &[], state);
        assert_eq!(
            report.status,
            FormalStatus::Conforms,
            "{answers:?} {state}: {}",
            report.message
        );
    }

    let lost = "request 2 answered 200, but its action OpenAndDebit(t2) did not take effect";
    let kept = "request 2 answered 409, but its action OpenAndDebit(t2) took effect";
    for (answers, state, wrong) in [
        ([yes, yes], only_t1, vec![lost]),
        ([yes, no], both, vec![kept]),
        ([None, no], both, vec![kept]),
        (
            [no, yes],
            only_t1,
            vec![
                "request 1 answered 409, but its action OpenAndDebit(t1) took effect",
                lost,
            ],
        ),
    ] {
        let report = open_both(answers, &[], state);
        assert_eq!(report.status, FormalStatus::Mismatch, "{answers:?} {state}");
        let message = format!("Wrong answer: {}.", wrong.join("; "));
        assert_eq!(report.message, message, "{answers:?} {state}");
        let hints = report.diagnostics.unwrap().hints.join("\n");
        assert_eq!(
            hints.contains("effect_optional: true"),
            wrong.contains(&lost),
            "{hints}"
        );
    }

    // Whatever the answers, no order of the actions explains this state.
    let impossible = r#"{ available: 3, status: { t1: "PROCESSING", t2: "PROCESSING" } }"#;
    let report = open_both([yes, yes], &[], impossible);
    assert!(
        report.message.contains("2 concurrent actions"),
        "{}",
        report.message
    );
}

#[test]
fn a_request_that_is_no_action_may_have_no_effect() {
    let trace = |burst: &str, state: &str| {
        let observation = format!("{{ burst: {burst}, state: {state} }}");
        check_wallet(0, &[], &[WALLET_INIT, &observation]).status
    };
    let opened = r#"{ available: 3, status: { t1: "PROCESSING", t2: "NONE" } }"#;
    let (conforms, mismatch) = (FormalStatus::Conforms, FormalStatus::Mismatch);
    assert_eq!(trace("[null, null]", WALLET_INIT_STATE), conforms);
    assert_eq!(trace("[null, null]", opened), mismatch);
    let open = |tx| format!("[null, {{ action: OpenAndDebit, params: [{tx}] }}]");
    assert_eq!(trace(&open("t1"), opened), conforms);
    assert_eq!(trace(&open("t2"), opened), mismatch);
}

#[test]
fn an_internal_step_may_happen_while_a_request_is_refused() {
    // Both opens were refused, and an internal step opened `t1` before the observation.
    let state = r#"{ available: 3, status: { t1: "PROCESSING", t2: "NONE" } }"#;
    let no = Some(false);
    let report = open_both([no, no], &["OpenAndDebit"], state);
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
    assert_eq!(report.inferred_actions, ["OpenAndDebit"]);
    assert!(report.covered_actions.is_empty());
    let last = report.behavior.last().unwrap();
    assert_eq!((last.stutter, last.observation_index), (true, Some(2)));
    // The internal step does not stand in for the request that was answered with a success.
    let report = open_both([Some(true), no], &["OpenAndDebit"], WALLET_INIT_STATE);
    assert_eq!(report.status, FormalStatus::Mismatch);
}

#[test]
fn the_hint_of_a_burst_names_only_steps_outside_it() {
    let refund = |hidden, actions: &[&str]| {
        let trace = [
            WALLET_INIT,
            r#"{ action: OpenAndDebit, params: [t1] }"#,
            r#"{ burst: [{ action: Refund, params: [t1] }], state: { status: { t1: "REFUNDED", "...": 0 } } }"#,
        ];
        check_wallet(hidden, actions, &trace)
    };
    let hints = refund(0, &[]).diagnostics.unwrap().hints.join("\n");
    assert!(hints.contains("if Approve(t1) had happened"), "{hints}");
    assert!(hints.contains("hidden: 1"), "{hints}");
    assert_eq!(refund(1, &["Approve"]).status, FormalStatus::Conforms);

    // When the burst had no effect, the hint names the step that explains the state alone.
    let opened = r#"{ burst: [{ action: Refund, params: [t1] }], state: { status: { t1: "PROCESSING", "...": 0 } } }"#;
    let report = check_wallet(0, &[], &[WALLET_INIT, opened]);
    assert_eq!(report.status, FormalStatus::Mismatch);
    let hints = report.diagnostics.unwrap().hints.join("\n");
    assert!(hints.contains("if OpenAndDebit(t1) had"), "{hints}");
}

#[test]
fn a_burst_conforms_when_an_unobserved_step_commutes_with_it() {
    // OpenAndDebit(t1) then Approve(t2) reaches the same state first, and does not end the burst.
    let trace = [
        WALLET_INIT,
        r#"{ action: OpenAndDebit, params: [t2], state: { available: 3 } }"#,
        r#"{ burst: [{ action: OpenAndDebit, params: [t1] }], state: { available: 1, status: { t1: "PROCESSING", t2: "APPROVED" } } }"#,
    ];
    let listed = check_wallet(1, &["Approve"], &trace);
    assert_eq!(listed.status, FormalStatus::Conforms, "{}", listed.message);
    assert_eq!(listed.inferred_actions, ["Approve"]);

    let strict = check_wallet(0, &[], &trace);
    assert_eq!(strict.status, FormalStatus::Mismatch);
    let hints = strict.diagnostics.unwrap().hints.join("\n");
    assert!(hints.contains("if Approve(t2) had happened"), "{hints}");
}

#[test]
fn an_inferred_action_is_not_coverage() {
    let report = check_wallet(
        1,
        &["OpenAndDebit"],
        &[
            WALLET_INIT,
            r#"{ action: Approve, params: [t1], state: { status: { t1: "APPROVED", "...": 0 } } }"#,
        ],
    );
    let coverage = compute_model_coverage(
        &wallet_formal_spec(FormalMode::Strict),
        &wallet_defaults(),
        &[fixtures_root()],
        &[SuiteFormalRun {
            spec_id: "approve".to_string(),
            report,
        }],
        WitnessBudget::default(),
    )
    .expect("coverage");
    let names = |actions: &[CoveredAction]| -> Vec<String> {
        actions.iter().map(|a| a.action.clone()).collect()
    };
    assert_eq!(names(&coverage.covered_actions), ["Approve"]);
    assert_eq!(names(&coverage.inferred_actions), ["OpenAndDebit"]);
    let mut uncovered = coverage.uncovered_actions.iter();
    assert!(uncovered.any(|u| u.action == "OpenAndDebit"));
    assert_eq!(coverage.coverage_pct.round(), 17.0); // 1 of 6
}

#[test]
fn hidden_steps_need_a_list_of_actions_the_model_has() {
    let check = |hidden: Option<u32>, actions: &[&str], default_hidden: u32| {
        let mut formal = wallet_formal_spec(FormalMode::Strict);
        formal.hidden = hidden;
        formal.hidden_actions = actions.iter().map(|a| a.to_string()).collect();
        let mut defaults = wallet_defaults();
        defaults.default_hidden = default_hidden;
        validate_model(&formal, &defaults, &[fixtures_root()]).map_err(|e| {
            assert_eq!(e.kind, FormalLoadErrorKind::HiddenActions);
            e.message
        })
    };
    assert_eq!(FormalDefaults::default().default_hidden, 0);
    assert!(check(None, &[], 0).is_ok());
    assert!(check(Some(0), &[], 4).is_ok());
    assert!(check(Some(2), &["Approve"], 0).is_ok());

    let err = check(Some(2), &[], 0).unwrap_err();
    assert!(err.contains("formal.hidden is 2"), "{err}");
    assert!(err.contains("hidden_actions"), "{err}");
    let err = check(None, &[], 4).unwrap_err();
    assert!(err.contains("formal.default_hidden"), "{err}");
    let err = check(Some(1), &["Approve", "Aprove"], 0).unwrap_err();
    assert!(err.contains("'Aprove' is not an action"), "{err}");
    assert!(err.contains("Approve, Cancel"), "{err}");

    // `Next` names the steps without an operator, which could be all of them.
    let tmp = tempfile::tempdir().unwrap();
    let module = "---- MODULE M ----\nEXTENDS Integers\nVARIABLE x\nInit == x = 0\nStep == x' = x + 1\nNext == Step \\/ (x > 0 /\\ x' = 0)\nSpec == Init /\\ [][Next]_x\n====\n";
    std::fs::write(tmp.path().join("M.tla"), module).unwrap();
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.spec = "M.tla".to_string();
    formal.hidden = Some(1);
    for (specification, next) in [(Some("Spec"), None), (None, Some("Next"))] {
        formal.specification = specification.map(str::to_string);
        formal.next = next.map(str::to_string);
        formal.init = next.map(|_| "Init".to_string());
        let mut validate = |action: &str| {
            formal.hidden_actions = vec![action.to_string()];
            validate_model(&formal, &wallet_defaults(), &[tmp.path().to_path_buf()])
        };
        assert_eq!(validate("Step").unwrap().declared_actions, ["Next", "Step"]);
        let err = validate("Next").unwrap_err().message;
        assert!(err.contains("without a name of its own"), "{err}");
    }
}

/// A name may go unobserved only when it stands for one action: `Ok`, or what the refusal says.
#[test]
fn a_name_that_groups_actions_cannot_be_hidden() {
    let post = "Post(i) == q' = <<>> /\\ paid' = paid + q[i]\nAsk == Len(q) < 2 /\\ q' = Append(q, 1) /\\ UNCHANGED paid\nPay == paid > 0 /\\ paid' = paid - 1 /\\ UNCHANGED q\n";
    let next = "\nNext == System \\/ Ask";
    let loose = "(paid > 5 /\\ paid' = 0 /\\ UNCHANGED q)";
    let any_post = "(\\E i \\in 1..Len(q) : Post(i))";
    let check = |system: &str, name: &str| {
        let tmp = tempfile::tempdir().unwrap();
        let next = if system.contains("Next ==") { "" } else { next };
        let module = format!(
            "---- MODULE M ----\nEXTENDS Integers, Sequences\nVARIABLES q, paid\nInit == q = <<>> /\\ paid = 0\n{post}{system}{next}\n====\n"
        );
        std::fs::write(tmp.path().join("M.tla"), module).unwrap();
        let mut formal = wallet_formal_spec(FormalMode::Strict);
        formal.spec = "M.tla".to_string();
        formal.cfg = None;
        formal.constants.clear();
        formal.invariants.clear();
        formal.specification = None;
        formal.init = Some("Init".to_string());
        formal.next = Some("Next".to_string());
        formal.hidden = Some(1);
        formal.hidden_actions = vec![name.to_string()];
        let roots = [tmp.path().to_path_buf()];
        validate_model(&formal, &wallet_defaults(), &roots).map_err(|e| {
            assert_eq!(e.kind, FormalLoadErrorKind::HiddenActions, "{system}: {e}");
            e.message
        })
    };

    let instance = "---- MODULE I ----\nCONSTANTS A, B\nVARIABLES a, b\nGo == a' = 1 /\\ UNCHANGED b\nBoth == A \\/ B\n====";
    let one_action = [
        // Another operator does all of it, behind a guard or an `\E`.
        format!("System == {any_post}"),
        "System == paid = 0 /\\ \\E i \\in 1..Len(q) : i > 1 /\\ Post(i)".to_string(),
        // Alternatives without a name are cases of the action.
        format!("System == {loose} \\/ (paid = 1 /\\ paid' = 7 /\\ UNCHANGED q)"),
        // One case, or some of the variables, left to an operator.
        "Zero == paid' = 0\nKeep == UNCHANGED q\nSystem == IF paid > 5 THEN Zero /\\ Keep ELSE paid' = 9 /\\ Keep".to_string(),
        format!("System == IF paid > 5 THEN Pay ELSE {loose}"),
        "Zero == paid' = 0\nOne == paid' = 1\nSystem == q' = <<>> /\\ IF paid > 5 THEN Zero ELSE One".to_string(),
        "Zero == paid' = 0\nSystem == q' = <<>> /\\ (Zero \\/ paid' = 1)".to_string(),
        "Zero == paid' = 0\nOne == paid' = 1\nSystem == (IF paid > 5 THEN Zero ELSE One) /\\ UNCHANGED q".to_string(),
        "Zero == paid' = 0\nSystem == q' = <<>> /\\ ((paid > 5 /\\ Zero) \\/ (paid <= 5 /\\ paid' = 1))".to_string(),
        "RECURSIVE System(_)\nSystem(n) == IF n = 0 THEN paid' = 1 /\\ UNCHANGED q ELSE System(n - 1)\nNext == System(paid) \\/ Ask".to_string(),
        "RECURSIVE System(_), Odd(_)\nSystem(n) == IF n = 0 THEN Pay ELSE Odd(n - 1)\nOdd(n) == IF n = 0 THEN Pay ELSE System(n - 1)\nAnyPay == System(paid)\nNext == AnyPay \\/ Ask".to_string(),
        // `ENABLED` is a condition.
        format!("Can(A) == ENABLED A\nCannot == LET A == Pay IN ~ENABLED A\nSystem == (Can(Pay) \\/ Cannot) /\\ {loose}"),
    ];
    for system in &one_action {
        let ok = check(system, "System").map(|m| m.warnings);
        assert_eq!(ok, Ok(vec![]), "{system}");
    }

    let groups = [
        (format!("System == {any_post} \\/ {loose}"), "Post, steps without a name (line 8)"),
        (format!("System == {any_post} \\/ Pay"), "Pay, Post"),
        // The steps of `Pay` have their name. The one without is called `System`.
        (format!("System == Pay \\/ {loose}"), "Pay, steps without a name (line 8)"),
        // None is called `System`, which used to be "not an action".
        ("System == Pay \\/ Ask".to_string(), "Ask, Pay"),
        ("System == paid = 1 /\\ (Pay \\/ Ask)".to_string(), "Ask, Pay"),
        ("Zero == paid' = 0\nOne == paid' = 1\nSystem == q' = <<>> /\\ (Zero \\/ One)".to_string(), "One, Zero"),
        (format!("System == (paid = 1 /\\ Pay) \\/ {loose}"), "Pay, steps without a name (line 8)"),
        ("System == IF paid = 1 THEN Pay ELSE Ask".to_string(), "Ask, Pay"),
        ("System == CASE paid = 1 -> Pay [] paid = 2 -> Ask [] OTHER -> UNCHANGED <<q, paid>>".to_string(), "Ask, Pay, steps"),
        // A group inside, by its own name or as the only thing there is.
        (format!("Inner == {any_post} \\/ Pay\nSystem == Inner \\/ {loose}"), "Pay, Post, steps"),
        ("Inner(i) == Post(i) \\/ Pay\nSystem == \\E i \\in 1..Len(q) : Inner(i)".to_string(), "Pay, Post"),
        (format!("System == LET Go == {loose} IN Go \\/ {any_post}"), "Go, Post"),
        ("Inner == Pay \\/ Ask\nSystem == Inner /\\ paid' < 9".to_string(), "Ask, Pay"),
        ("System == paid' < 9 /\\ (/\\ paid = 1\n  /\\ (Pay \\/ Ask))".to_string(), "Ask, Pay"),
        (format!("System == IF paid > 5 THEN Pay \\/ {loose} ELSE UNCHANGED <<q, paid>>"), "Pay, steps"),
        // `UNCHANGED` next to it changes nothing.
        ("Zero == paid' = 0\nSystem == (Zero \\/ paid' = 7) /\\ UNCHANGED q".to_string(), "Zero, steps"),
        // Cases of cases, and a case that is a group.
        ("System == IF paid = 0 THEN Ask ELSE IF paid = 1 THEN paid' = 0 /\\ UNCHANGED q ELSE Pay".to_string(), "Ask, Pay, steps"),
        (format!("Inner == Pay \\/ Ask\nSystem == IF paid = 1 THEN Inner ELSE {loose}"), "Ask, Pay, steps"),
        (format!("System == (IF paid = 1 THEN Pay ELSE {loose}) \\/ (IF paid = 2 THEN Ask ELSE {loose})"), "Ask, Pay, steps"),
        ("System == ((paid = 0 /\\ Ask) \\/ (paid > 0 /\\ Pay)) /\\ paid' < 9".to_string(), "Ask, Pay"),
        ("System == \\A i \\in {1} : Pay \\/ Ask".to_string(), "Ask, Pay"),
        ("Can(A) == ENABLED A\nInner == Pay \\/ Ask\nSystem == Can(Pay) /\\ Inner".to_string(), "Ask, Pay"),
        (format!("{instance}\nSystem == Pay \\/ LET J == INSTANCE I WITH A <- Ask, B <- Pay, a <- paid, b <- q IN J!Go"), "J!Go, Pay"),
        (format!("{instance}\nJ == INSTANCE I WITH A <- Ask, B <- Pay, a <- paid, b <- q\nSystem == paid < 5 /\\ J!Both"), "Ask, Pay"),
        // An operator that is given the action.
        ("System(A) == paid < 9 /\\ A\nNext == System(Pay) \\/ System(Ask)".to_string(), "Ask, Pay"),
        ("System(A(_)) == \\E i \\in 1..Len(q) : A(i)\nOther(i) == q' = <<i>> /\\ UNCHANGED paid\nNext == System(Post) \\/ System(Other)".to_string(), "Other, Post"),
        ("Id(X) == X\nApply(Op(_)) == Op(Pay) \\/ Op(Ask)\nSystem == paid < 5 /\\ Apply(Id)".to_string(), "Ask, Pay"),
        ("Wrap(A) == paid < 5 /\\ A\nSystem == paid' < 9 /\\ (Wrap(Wrap(Pay)) \\/ Wrap(Ask))".to_string(), "Ask, Pay"),
        // Shared by many paths.
        (format!("G0 == Pay \\/ Ask\n{}System == paid < 5 /\\ G40", (1..=40).map(|i| format!("G{i} == G{0} \\/ G{0}\n", i - 1)).collect::<String>()), "Ask, Pay"),
        // Without an end.
        ("RECURSIVE Loop(_)\nLoop(A) == A \\/ Loop(A /\\ paid < 9)\nSystem == paid < 5 /\\ Loop(Pay)".to_string(), ""),
    ];
    for (system, inside) in &groups {
        let err = check(system, "System").unwrap_err();
        assert!(err.contains("'System' groups actions: "), "{system}: {err}");
        assert!(err.contains(inside), "{system}: {err}");
    }
    let unknown = "Done == paid = 1\nNext == Ask \\/ Done";
    let err = check(unknown, "Done").unwrap_err();
    assert!(err.contains("which steps 'Done' stands for"), "{err}");
    let two = "A == LET System == paid' = 1 /\\ UNCHANGED q IN System\nB == LET System == paid' = 2 /\\ UNCHANGED q IN System\nNext == A \\/ B \\/ Ask";
    let err = check(two, "System").unwrap_err();
    assert!(
        err.contains("different operators (line 8, line 9)"),
        "{err}"
    );

    // An action of the file that lost its name.
    let system = format!("System == {any_post} \\/ {loose}");
    let lost = [
        (
            system.as_str(),
            "Post",
            "over a set that depends on the state, so its steps are called 'System'",
        ),
        (
            "System == \\E i \\in {} : Post(i)",
            "Post",
            "over a set that is empty with these constants",
        ),
        (
            "Zero == paid' = 0\nSystem == q' = <<>> /\\ Zero",
            "Zero",
            "its steps are called 'System'",
        ),
        (
            "System == Pay",
            "System",
            "the steps of 'System' are called 'Pay'",
        ),
        (system.as_str(), "Nope", "Its actions are: Ask, System."),
    ];
    for (system, name, why) in lost {
        let err = check(system, name).unwrap_err();
        let not_an_action = format!("'{name}' is not an action of M");
        assert!(
            err.contains(&not_an_action) && err.contains(why),
            "{system}: {err}"
        );
    }

    // The way out that the message gives.
    let fixed = format!("Reset == {loose}\nAnyPost == {any_post}\nSystem == AnyPost \\/ Reset");
    for name in ["AnyPost", "Reset", "Ask"] {
        let model = check(&fixed, name).unwrap();
        assert_eq!(model.declared_actions, ["AnyPost", "Ask", "Reset"]);
        assert!(model.warnings.is_empty());
    }
    // To observe a group is allowed, with a warning.
    let model = check(&system, "Ask").unwrap();
    assert_eq!(model.warnings.len(), 1);
    assert!(model.warnings[0].contains("'System' groups actions: Post"));
}

#[test]
fn illegal_transition_yields_mismatch_with_diagnostics_and_respects_mode() {
    let root = fixtures_root();
    let defaults = wallet_defaults();
    let mut strict = wallet_formal_spec(FormalMode::Strict);
    strict.hidden = Some(0);
    strict.stutter = Some(false);

    let empty = BTreeMap::new();
    let vars = BTreeMap::new();
    let obs1 = project(
        r#"
state:
  available: 5
  status:
    t1: "NONE"
    "...": 0
"#,
        None,
        &empty,
        &vars,
        None,
        Some("initial"),
    );
    // Illegal: Approve directly from NONE without OpenAndDebit.
    let obs2 = project(
        r#"
action: Approve
params: ["t1"]
state:
  available: 5
  status:
    t1: "APPROVED"
    "...": 0
"#,
        None,
        &empty,
        &vars,
        Some(1),
        Some("illegal direct approve"),
    );

    let strict_report = check_formal_trace(
        &strict,
        &defaults,
        std::slice::from_ref(&root),
        &[obs1.clone(), obs2.clone()],
    )
    .expect("strict check runs");

    assert_eq!(strict_report.status, FormalStatus::Mismatch);
    assert_eq!(strict_report.verdict_effect(), VerdictEffect::Fail);
    assert_eq!(strict_report.matched, 1);

    let diag = strict_report
        .diagnostics
        .as_ref()
        .expect("mismatch diagnostics present");
    assert_eq!(diag.failed_observation_index, Some(2));
    assert_eq!(diag.step_index, Some(1));
    assert_eq!(diag.step_name.as_deref(), Some("illegal direct approve"));
    assert!(!diag.before.is_empty(), "before frontier expected");
    assert!(!diag.nearest.is_empty(), "nearest steps expected");
    assert!(!diag.enabled.is_empty(), "enabled actions expected");

    // Same trace in advisory mode must NOT fail the verdict.
    let mut advisory = strict;
    advisory.mode = FormalMode::Advisory;
    let adv_report =
        check_formal_trace(&advisory, &defaults, &[root], &[obs1, obs2]).expect("advisory runs");
    assert_eq!(adv_report.status, FormalStatus::Mismatch);
    assert_eq!(adv_report.verdict_effect(), VerdictEffect::Advisory);
}

#[test]
fn invariant_violation_reports_invariant_name_and_fails_in_strict_mode() {
    let root = fixtures_root();
    let defaults = wallet_defaults();
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.hidden = Some(0);
    // Allow overdraft in the model so OpenAndDebit produces available = -1,
    // violating AvailableNeverNegative.
    formal
        .constants
        .insert("AllowOverdraft".into(), json!(true));
    formal.constants.insert("InitialBalance".into(), json!(1));
    formal.constants.insert("Amount".into(), json!(2));
    formal.constants.insert("Fee".into(), json!(0));

    let empty = BTreeMap::new();
    let vars = BTreeMap::new();
    let obs1 = project(
        r#"
state:
  available: 1
  status:
    t1: "NONE"
    "...": 0
"#,
        None,
        &empty,
        &vars,
        None,
        Some("initial"),
    );
    let obs2 = project(
        r#"
action: OpenAndDebit
params: ["t1"]
state:
  available: -1
  status:
    t1: "PROCESSING"
    "...": 0
"#,
        None,
        &empty,
        &vars,
        Some(1),
        Some("overdraft debit"),
    );

    let report = check_formal_trace(
        &formal,
        &defaults,
        std::slice::from_ref(&root),
        &[obs1.clone(), obs2.clone()],
    )
    .expect("check runs");
    assert_eq!(report.status, FormalStatus::Invariant);
    assert_eq!(report.verdict_effect(), VerdictEffect::Fail);
    let diag = report
        .diagnostics
        .as_ref()
        .expect("invariant diagnostics present");
    assert_eq!(
        diag.invariant_name.as_deref(),
        Some("AvailableNeverNegative")
    );
    assert_eq!(diag.step_index, Some(1));
    assert_eq!(report.behavior.len(), 2);
    assert_eq!(report.behavior[1].state["available"], json!(-1));

    // Advisory mode turns invariant violation into Advisory.
    formal.mode = FormalMode::Advisory;
    let adv = check_formal_trace(&formal, &defaults, &[root], &[obs1, obs2]).expect("runs");
    assert_eq!(adv.status, FormalStatus::Invariant);
    assert_eq!(adv.verdict_effect(), VerdictEffect::Advisory);
}

#[test]
fn compute_model_coverage_aggregates_actions_and_synthesizes_valid_minimal_witnesses() {
    let root = fixtures_root();
    let defaults = wallet_defaults();
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.hidden = Some(0);
    formal.stutter = Some(false);

    let empty = BTreeMap::new();
    let vars = BTreeMap::new();

    // Trace 1: covers OpenAndDebit + Approve.
    let run_approve = check_formal_trace(
        &formal,
        &defaults,
        std::slice::from_ref(&root),
        &[
            project(
                r#"state: { available: 5, status: { t1: "NONE", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                None,
                None,
            ),
            project(
                r#"action: OpenAndDebit
params: ["t1"]
state: { available: 3, status: { t1: "PROCESSING", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                Some(1),
                Some("open"),
            ),
            project(
                r#"action: Approve
params: ["t1"]
state: { available: 3, status: { t1: "APPROVED", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                Some(2),
                Some("approve"),
            ),
        ],
    )
    .expect("run_approve");
    assert_eq!(run_approve.status, FormalStatus::Conforms);

    // Trace 2: covers OpenAndDebit + FailAndReverse.
    let run_fail = check_formal_trace(
        &formal,
        &defaults,
        std::slice::from_ref(&root),
        &[
            project(
                r#"state: { available: 5, status: { t1: "NONE", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                None,
                None,
            ),
            project(
                r#"action: OpenAndDebit
params: ["t1"]
state: { available: 3, status: { t1: "PROCESSING", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                Some(1),
                Some("open"),
            ),
            project(
                r#"action: FailAndReverse
params: ["t1"]
state: { available: 5, status: { t1: "FAILED", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                Some(2),
                Some("fail"),
            ),
        ],
    )
    .expect("run_fail");
    assert_eq!(run_fail.status, FormalStatus::Conforms);

    // Trace 3 (mismatch): must NOT count toward coverage even if its prefix ran Cancel.
    let run_mismatch = check_formal_trace(
        &formal,
        &defaults,
        std::slice::from_ref(&root),
        &[
            project(
                r#"state: { available: 5, status: { t1: "NONE", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                None,
                None,
            ),
            project(
                r#"action: Cancel
params: ["t1"]
state: { available: 5, status: { t1: "CANCELLED", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                Some(1),
                Some("cancel"),
            ),
            project(
                r#"action: Approve
params: ["t1"]
state: { available: 5, status: { t1: "APPROVED", "...": 0 } }"#,
                None,
                &empty,
                &vars,
                Some(2),
                Some("illegal after cancel"),
            ),
        ],
    )
    .expect("run_mismatch");
    assert_eq!(run_mismatch.status, FormalStatus::Mismatch);

    let suite_runs = vec![
        SuiteFormalRun {
            spec_id: "spec-approve".to_string(),
            report: run_approve,
        },
        SuiteFormalRun {
            spec_id: "spec-fail".to_string(),
            report: run_fail,
        },
        SuiteFormalRun {
            spec_id: "spec-mismatch".to_string(),
            report: run_mismatch,
        },
    ];

    let coverage = compute_model_coverage(
        &formal,
        &defaults,
        std::slice::from_ref(&root),
        &suite_runs,
        WitnessBudget {
            max_states: 10_000,
            max_depth: 10,
            respect_constraints: true,
        },
    )
    .expect("compute coverage");

    assert_eq!(coverage.total_actions, 6);
    assert!((coverage.coverage_pct - 50.0).abs() < 1e-9);

    let covered_map: BTreeMap<_, _> = coverage
        .covered_actions
        .iter()
        .map(|c| (c.action.as_str(), (c.executions, c.spec_ids.clone())))
        .collect();
    assert_eq!(
        covered_map["OpenAndDebit"],
        (2, vec!["spec-approve".to_string(), "spec-fail".to_string()])
    );
    assert_eq!(
        covered_map["Approve"],
        (1, vec!["spec-approve".to_string()])
    );
    assert_eq!(
        covered_map["FailAndReverse"],
        (1, vec!["spec-fail".to_string()])
    );

    let uncovered_map: BTreeMap<_, _> = coverage
        .uncovered_actions
        .iter()
        .map(|u| (u.action.as_str(), u))
        .collect();
    assert_eq!(uncovered_map.len(), 3);

    // Cancel: shortest path is Init -> Cancel (len 2).
    let cancel = uncovered_map["Cancel"];
    assert_eq!(cancel.status, WitnessStatus::Found);
    assert!(!cancel.unreachable_within_budget);
    let cancel_w = cancel.witness.as_ref().expect("Cancel witness");
    assert_eq!(cancel_w.len(), 2);
    assert_eq!(cancel_w[0].action, None);
    assert_eq!(cancel_w[1].action.as_deref(), Some("Cancel"));

    // Refund: shortest path is Init -> OpenAndDebit -> Approve -> Refund (len 4).
    let refund = uncovered_map["Refund"];
    assert_eq!(refund.status, WitnessStatus::Found);
    assert!(!refund.unreachable_within_budget);
    let refund_w = refund.witness.as_ref().expect("Refund witness");
    assert_eq!(refund_w.len(), 4);
    assert_eq!(refund_w[0].action, None);
    assert_eq!(refund_w[1].action.as_deref(), Some("OpenAndDebit"));
    assert_eq!(refund_w[2].action.as_deref(), Some("Approve"));
    assert_eq!(refund_w[3].action.as_deref(), Some("Refund"));

    // Prove the synthesized Refund witness is itself a valid TLA+ behavior!
    let witness_obs: Vec<ProjectedObservation> = refund_w
        .iter()
        .enumerate()
        .map(|(i, step)| ProjectedObservation {
            action: step.action.clone(),
            // Every action of these is on t1.
            params: step.action.as_ref().map(|_| json!(["t1"])),
            burst: Vec::new(),
            state: step.state.clone(),
            step_index: (i > 0).then_some(i),
            step_name: step.action.clone(),
            actors: Vec::new(),
            read: None,
        })
        .collect();
    let rechecked = check_formal_trace(
        &formal,
        &defaults,
        std::slice::from_ref(&root),
        &witness_obs,
    )
    .expect("recheck witness");
    assert_eq!(rechecked.status, FormalStatus::Conforms);

    // DeadAction: genuinely unreachable within complete finite state space.
    let dead = uncovered_map["DeadAction"];
    assert_eq!(dead.status, WitnessStatus::Unreachable);
    assert!(!dead.unreachable_within_budget);
    assert!(dead.witness.is_none());

    // Tight depth budget (max_depth = 1): Cancel (depth 1) is found, Refund (depth 3)
    // is marked unreachable_within_budget.
    let tight = compute_model_coverage(
        &formal,
        &defaults,
        &[root],
        &suite_runs,
        WitnessBudget {
            max_states: 100,
            max_depth: 1,
            respect_constraints: true,
        },
    )
    .expect("tight coverage");
    let tight_map: BTreeMap<_, _> = tight
        .uncovered_actions
        .iter()
        .map(|u| (u.action.as_str(), u))
        .collect();
    assert_eq!(tight_map["Cancel"].status, WitnessStatus::Found);
    assert_eq!(
        tight_map["Refund"].status,
        WitnessStatus::UnreachableWithinBudget
    );
    assert!(tight_map["Refund"].unreachable_within_budget);
}

#[test]
fn write_formal_report_redacts_secrets_and_jwts_atomically() {
    let root = fixtures_root();
    let defaults = wallet_defaults();
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.hidden = Some(0);

    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.signature_part_xyz";
    let runtime_secret = "qa-secret-998877";
    let empty = BTreeMap::new();
    let vars = BTreeMap::new();

    let obs = project(
        r#"state: { available: 5, status: { t1: "NONE", "...": 0 } }"#,
        None,
        &empty,
        &vars,
        Some(1),
        Some(&format!("call with {jwt} and {runtime_secret}")),
    );
    let mut report = check_formal_trace(&formal, &defaults, &[root], &[obs]).expect("runs");
    report.message = format!("checked token {jwt} secret {runtime_secret}");

    let tmp = tempfile::tempdir().unwrap();
    let out_path = tmp.path().join("formal.json");
    write_formal_report(&out_path, &report, &[runtime_secret.to_string()]).expect("write report");

    let on_disk = std::fs::read_to_string(&out_path).unwrap();
    assert!(!on_disk.contains(jwt), "JWT leaked into formal.json");
    assert!(
        !on_disk.contains(runtime_secret),
        "runtime secret leaked into formal.json"
    );
    assert!(on_disk.contains("<redacted-jwt>"));
    assert!(on_disk.contains("<redacted>"));
    assert!(!tmp.path().join("formal.json.tmp").exists());

    // Deserializes cleanly back into FormalReport.
    let parsed: FormalReport = serde_json::from_str(&on_disk).unwrap();
    assert_eq!(parsed.status, FormalStatus::Conforms);
}

#[test]
fn load_errors_return_structured_kinds_for_inconclusive_mapping() {
    let tmp = tempfile::tempdir().unwrap();
    let defaults = FormalDefaults::default();

    // 1. Missing .tla
    let mut missing = wallet_formal_spec(FormalMode::Strict);
    missing.spec = "DoesNotExist.tla".to_string();
    let err = validate_model(&missing, &defaults, &[tmp.path().to_path_buf()]).unwrap_err();
    assert_eq!(err.kind, FormalLoadErrorKind::SpecNotFound);

    // 2. Explicit missing .cfg
    let mut missing_cfg = wallet_formal_spec(FormalMode::Strict);
    missing_cfg.cfg = Some("missing.cfg".to_string());
    let err = validate_model(&missing_cfg, &wallet_defaults(), &[fixtures_root()]).unwrap_err();
    assert_eq!(err.kind, FormalLoadErrorKind::CfgNotFound);

    // 3. Broken TLA+ syntax
    std::fs::write(
        tmp.path().join("Broken.tla"),
        "---- MODULE Broken ----\nInit == x = \n====\n",
    )
    .unwrap();
    let mut broken = wallet_formal_spec(FormalMode::Strict);
    broken.spec = "Broken.tla".to_string();
    broken.init = Some("Init".to_string());
    broken.next = Some("Next".to_string());
    let err = validate_model(&broken, &defaults, &[tmp.path().to_path_buf()]).unwrap_err();
    assert_eq!(err.kind, FormalLoadErrorKind::TlaParseError);

    // 4. Invalid constant (null)
    let mut bad_const = wallet_formal_spec(FormalMode::Strict);
    bad_const.constants.insert("Amount".into(), Value::Null);
    let err = validate_model(&bad_const, &wallet_defaults(), &[fixtures_root()]).unwrap_err();
    assert_eq!(err.kind, FormalLoadErrorKind::InvalidConstant);

    // 5. FormalReport::from_load_error maps to Error -> Inconclusive (strict) / Advisory.
    let inc = FormalReport::from_load_error("Broken.tla", FormalMode::Strict, &err);
    assert_eq!(inc.status, FormalStatus::Error);
    assert_eq!(inc.verdict_effect(), VerdictEffect::Inconclusive);
}

// -----------------------------------------------------------------------------
// Larger models: `Shipment.tla` and `UploadLink.tla`.
// -----------------------------------------------------------------------------

#[test]
fn shipment_conforms_mismatch_and_invariant() {
    let root = fixtures_root();
    let defaults = FormalDefaults::default();
    let mut base_spec = FormalSpec {
        spec: "Shipment.tla".to_string(),
        cfg: Some("Shipment.cfg".to_string()),
        specification: None,
        init: None,
        next: None,
        constants: BTreeMap::new(),
        invariants: Vec::new(),
        hidden: None,
        hidden_actions: Vec::new(),
        stutter: Some(true),
        limit: Some(100_000),
        constraints: Some(true),
        mode: FormalMode::Strict,
        probes: BTreeMap::new(),
        observe_defaults: None,
        initial: None,
    };
    allow_hidden(&mut base_spec, 4, &defaults, &root);

    let empty = BTreeMap::new();
    let vars = BTreeMap::from([("order".to_string(), "o1".to_string())]);

    // 1. Conforming trace: Init -> PlaceAndTake -> (hidden carrier + notice) -> SHIPPED.
    let probes_init = BTreeMap::from([("stock".to_string(), json!([{ "available": 500 }]))]);
    let obs_init = project(
        r#"
state:
  available:
    from: probe.stock.0.available
    as: int
    divide_by: 100
  status:
    o1: "NONE"
    "...": 0
  taken:
    o1: 0
    "...": 0
"#,
        None,
        &probes_init,
        &vars,
        None,
        Some("initial"),
    );

    let probes_open = BTreeMap::from([
        ("stock".to_string(), json!([{ "available": 300 }])),
        (
            "order".to_string(),
            json!([{ "status": "PROCESSING", "taken": 1 }]),
        ),
    ]);
    let obs_open = project(
        r#"
action: PlaceAndTake
params: ["{{order}}"]
state:
  available:
    from: probe.stock.0.available
    as: int
    divide_by: 100
  status:
    o1: { from: probe.order.0.status }
    "...": 0
  taken:
    o1: { from: probe.order.0.taken, as: int }
    "...": 0
"#,
        None,
        &probes_open,
        &vars,
        Some(1),
        Some("place order"),
    );

    let probes_approved = BTreeMap::from([
        ("stock".to_string(), json!([{ "available": 300 }])),
        ("order".to_string(), json!([{ "status": "SHIPPED" }])),
    ]);
    let obs_approved = project(
        r#"
action: ConsumeDelivery
params: ["{{order}}"]
state:
  available:
    from: probe.stock.0.available
    as: int
    divide_by: 100
  status:
    o1: { from: probe.order.0.status }
    "...": 0
"#,
        None,
        &probes_approved,
        &vars,
        Some(2),
        Some("consume the delivery notice"),
    );

    let ok = check_formal_trace(
        &base_spec,
        &defaults,
        std::slice::from_ref(&root),
        &[obs_init.clone(), obs_open.clone(), obs_approved],
    )
    .expect("Shipment conforming check");
    assert_eq!(ok.status, FormalStatus::Conforms, "{}", ok.message);
    assert_eq!(ok.verdict_effect(), VerdictEffect::Pass);
    assert!(ok.covered_actions.contains(&"PlaceAndTake".to_string()));
    assert!(ok.covered_actions.contains(&"ConsumeDelivery".to_string()));

    // 1b. Suite coverage + minimal witness synthesis on Shipment.tla (1-order slice for fast BFS).
    let mut cov_spec = base_spec.clone();
    cov_spec.constants.insert("Orders".into(), json!(["o1"]));
    let cov = compute_model_coverage(
        &cov_spec,
        &defaults,
        std::slice::from_ref(&root),
        &[SuiteFormalRun {
            spec_id: "shipment-delivered".to_string(),
            report: ok,
        }],
        WitnessBudget {
            max_states: 5_000,
            max_depth: 12,
            respect_constraints: true,
        },
    )
    .expect("Shipment coverage");
    assert!(cov.total_actions >= 15);
    assert!(
        cov.covered_actions
            .iter()
            .any(|c| c.action == "PlaceAndTake")
    );
    assert!(
        cov.uncovered_actions
            .iter()
            .any(|u| u.action == "ConsumeReturn" && u.status == WitnessStatus::Found),
        "expected shortest witness for ConsumeReturn on Shipment.tla"
    );

    // 2. Illegal transition: units back in the stock while status becomes SHIPPED.
    let obs_illegal = project(
        r#"
action: ConsumeDelivery
params: ["{{order}}"]
state:
  available: 5
  status:
    o1: "SHIPPED"
    "...": 0
"#,
        None,
        &empty,
        &vars,
        Some(2),
        Some("illegal return on SHIPPED"),
    );
    let bad = check_formal_trace(
        &base_spec,
        &defaults,
        std::slice::from_ref(&root),
        &[obs_init, obs_open, obs_illegal],
    )
    .expect("Shipment mismatch check");
    assert_eq!(bad.status, FormalStatus::Mismatch);
    assert_eq!(bad.verdict_effect(), VerdictEffect::Fail);
    assert!(
        bad.diagnostics
            .as_ref()
            .is_some_and(|d| !d.nearest.is_empty())
    );

    // 3. Invariant violation on regression config (TakeWithOrder = FALSE, InitialStock = 2):
    // two concurrent orders take units after commit -> available = -2 violates StockNeverNegative.
    let mut reg_spec = base_spec;
    reg_spec.hidden = Some(0);
    reg_spec.stutter = Some(false);
    reg_spec
        .constants
        .insert("TakeWithOrder".into(), json!(false));
    reg_spec.constants.insert("InitialStock".into(), json!(2));
    reg_spec
        .constants
        .insert("Orders".into(), json!(["o1", "o2"]));

    let inv_trace = vec![
        project(
            r#"state: { available: 2, status: { o1: "NONE", o2: "NONE" } }"#,
            None,
            &empty,
            &vars,
            None,
            Some("initial"),
        ),
        project(
            r#"action: PlaceWithoutTaking
params: ["o1"]
state: { available: 2, status: { o1: "PROCESSING", o2: "NONE" } }"#,
            None,
            &empty,
            &vars,
            Some(1),
            Some("place o1 without taking"),
        ),
        project(
            r#"action: PlaceWithoutTaking
params: ["o2"]
state: { available: 2, status: { o1: "PROCESSING", o2: "PROCESSING" } }"#,
            None,
            &empty,
            &vars,
            Some(2),
            Some("place o2 without taking"),
        ),
        project(
            r#"action: TakeAfterCommit
params: ["o1"]
state: { available: 0 }"#,
            None,
            &empty,
            &vars,
            Some(3),
            Some("take for o1"),
        ),
        project(
            r#"action: TakeAfterCommit
params: ["o2"]
state: { available: -2 }"#,
            None,
            &empty,
            &vars,
            Some(4),
            Some("take for o2, below zero"),
        ),
    ];

    let inv_rep = check_formal_trace(&reg_spec, &defaults, &[root], &inv_trace)
        .expect("Shipment invariant check");
    assert_eq!(inv_rep.status, FormalStatus::Invariant);
    assert_eq!(inv_rep.verdict_effect(), VerdictEffect::Fail);
    assert_eq!(
        inv_rep
            .diagnostics
            .as_ref()
            .and_then(|d| d.invariant_name.as_deref()),
        Some("StockNeverNegative")
    );
}

#[test]
fn upload_link_conforms_mismatch_and_invariant() {
    let root = fixtures_root();
    let defaults = FormalDefaults::default();
    let mut base_spec = FormalSpec {
        spec: "UploadLink.tla".to_string(),
        cfg: Some("UploadLink.cfg".to_string()),
        specification: None,
        init: None,
        next: None,
        constants: BTreeMap::new(),
        invariants: Vec::new(),
        hidden: None,
        hidden_actions: Vec::new(),
        stutter: Some(true),
        limit: Some(100_000),
        constraints: Some(true),
        mode: FormalMode::Strict,
        probes: BTreeMap::new(),
        observe_defaults: None,
        initial: None,
    };
    allow_hidden(&mut base_spec, 2, &defaults, &root);

    let empty = BTreeMap::new();
    let vars = BTreeMap::new();

    // 1. Conforming lifecycle: Init -> Issue -> (hidden BindRead) BindWrite -> (hidden UploadRead) UploadWrite -> Cancel.
    let obs_init = project(
        r#"
state:
  status: "NONE"
  boundTo: "NONE"
  required: []
  emitted: 0
"#,
        None,
        &empty,
        &vars,
        None,
        Some("initial"),
    );

    let issue_out = json!({
        "status": "CREATED",
        "photos": ["COVER", "BACK"]
    });
    let obs_issue = project(
        r#"
action: Issue
state:
  status: { from: step.status }
  required:
    from: step.photos
    as: set
  boundTo:
    from: step.deviceId
    default: "NONE"
"#,
        Some(&issue_out),
        &empty,
        &vars,
        Some(1),
        Some("issue link"),
    );

    let bind_out = json!({ "status": "IN_PROGRESS", "deviceUuid": "device-uuid-alpha" });
    let obs_bind = project(
        r#"
action: BindWrite
params: [a]
state:
  status: { from: step.status }
  boundTo:
    from: step.deviceUuid
    map:
      device-uuid-alpha: a
      device-uuid-beta: b
"#,
        Some(&bind_out),
        &empty,
        &vars,
        Some(2),
        Some("bind device a"),
    );

    let upload_probes = BTreeMap::from([(
        "uploads".to_string(),
        json!([{ "cover_count": 1, "emitted_finished": 0 }]),
    )]);
    let obs_upload = project(
        r#"
action: UploadWrite
params: [a, COVER]
state:
  status: "IN_PROGRESS"
  uploads:
    COVER:
      from: probe.uploads.0.cover_count
      as: int
    "...": 0
  emitted:
    from: probe.uploads.0.emitted_finished
    as: int
"#,
        None,
        &upload_probes,
        &vars,
        Some(3),
        Some("upload the cover"),
    );

    let obs_cancel = project(
        r#"
action: Cancel
state:
  status: "CANCELLED"
  emitted: 0
"#,
        None,
        &empty,
        &vars,
        Some(4),
        Some("cancel open link"),
    );

    let ok = check_formal_trace(
        &base_spec,
        &defaults,
        std::slice::from_ref(&root),
        &[
            obs_init.clone(),
            obs_issue.clone(),
            obs_bind.clone(),
            obs_upload,
            obs_cancel.clone(),
        ],
    )
    .expect("UploadLink conforming check");
    assert_eq!(ok.status, FormalStatus::Conforms, "{}", ok.message);
    assert_eq!(ok.verdict_effect(), VerdictEffect::Pass);
    assert!(ok.inferred_actions.contains(&"BindRead".to_string()));
    assert!(ok.covered_actions.contains(&"BindWrite".to_string()));
    assert!(ok.covered_actions.contains(&"UploadWrite".to_string()));
    assert!(ok.covered_actions.contains(&"Cancel".to_string()));

    // 1b. Suite coverage + minimal witness synthesis on UploadLink.tla (1-device slice).
    let mut cov_spec = base_spec.clone();
    cov_spec.constants.insert("Devices".into(), json!(["a"]));
    let cov = compute_model_coverage(
        &cov_spec,
        &defaults,
        std::slice::from_ref(&root),
        &[SuiteFormalRun {
            spec_id: "upload-link-cancel".to_string(),
            report: ok,
        }],
        WitnessBudget {
            max_states: 5_000,
            max_depth: 10,
            respect_constraints: true,
        },
    )
    .expect("UploadLink coverage");
    assert!(cov.total_actions >= 10);
    assert!(
        cov.uncovered_actions
            .iter()
            .any(|u| u.action == "Expire" && u.status == WitnessStatus::Found),
        "expected shortest witness for Expire on UploadLink.tla"
    );

    // 2. Illegal transition: attempting to reopen a CANCELLED link back to IN_PROGRESS.
    let obs_reopen = project(
        r#"
state:
  status: "IN_PROGRESS"
"#,
        None,
        &empty,
        &vars,
        Some(5),
        Some("illegal reopen after cancel"),
    );
    let bad = check_formal_trace(
        &base_spec,
        &defaults,
        std::slice::from_ref(&root),
        &[obs_init.clone(), obs_issue.clone(), obs_cancel, obs_reopen],
    )
    .expect("UploadLink mismatch check");
    assert_eq!(bad.status, FormalStatus::Mismatch);
    assert_eq!(bad.verdict_effect(), VerdictEffect::Fail);

    // 3. Invariant violation on regression config (BindsOnce = FALSE):
    // device "a" binds, then device "b" binds the same link -> violates OneDevicePerLink.
    let mut reg_spec = base_spec;
    reg_spec.constants.insert("BindsOnce".into(), json!(false));

    let bind_b_out = json!({ "status": "IN_PROGRESS", "deviceUuid": "device-uuid-beta" });
    let obs_bind_b = project(
        r#"
action: BindWrite
params: [b]
state:
  status: { from: step.status }
  boundTo:
    from: step.deviceUuid
    map:
      device-uuid-alpha: a
      device-uuid-beta: b
"#,
        Some(&bind_b_out),
        &empty,
        &vars,
        Some(3),
        Some("bind device b too"),
    );

    let inv_rep = check_formal_trace(
        &reg_spec,
        &defaults,
        &[root],
        &[obs_init, obs_issue, obs_bind, obs_bind_b],
    )
    .expect("UploadLink invariant check");
    assert_eq!(inv_rep.status, FormalStatus::Invariant);
    assert_eq!(inv_rep.verdict_effect(), VerdictEffect::Fail);
    assert_eq!(
        inv_rep
            .diagnostics
            .as_ref()
            .and_then(|d| d.invariant_name.as_deref()),
        Some("OneDevicePerLink")
    );
}

/// `n` counts one at a time, except for `Jump`, which the property forbids.
#[test]
fn a_trace_that_only_a_forbidden_step_explains_violates_the_property() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Steps.tla"),
        "---- MODULE Steps ----\nEXTENDS Naturals\nVARIABLE n\nInit == n = 0\nInc == n' = n + 1\nJump == n' = n + 2\nNext == Inc \\/ Jump\nSpec == Init /\\ [][Next]_n\nOneByOne == [][n' = n + 1]_n\n====\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("Steps.cfg"),
        "SPECIFICATION Spec\nPROPERTY OneByOne\n",
    )
    .unwrap();
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.spec = "Steps.tla".to_string();
    let check = |observations: &[&str]| {
        let observations: Vec<_> = observations
            .iter()
            .enumerate()
            .map(|(i, yaml)| {
                let none = (BTreeMap::new(), BTreeMap::new());
                project(yaml, None, &none.0, &none.1, Some(i + 1), None)
            })
            .collect();
        let roots = [dir.path().to_path_buf()];
        check_formal_trace(&formal, &wallet_defaults(), &roots, &observations).expect("check runs")
    };
    let start = "state: { n: 0 }";

    let report = check(&[start, "{ action: Jump, state: { n: 2 } }"]);
    assert_eq!(report.status, FormalStatus::Invariant, "{}", report.message);
    assert_eq!(report.verdict_effect, VerdictEffect::Fail);
    assert!(report.message.contains("OneByOne"), "{}", report.message);

    // In a burst as well.
    let report = check(&[start, "{ burst: [{ action: Jump }], state: { n: 2 } }"]);
    assert_eq!(report.status, FormalStatus::Invariant, "{}", report.message);

    // Two increments explain the state without it, though the jump gets there first.
    let burst = "{ burst: [{ action: Jump }, { action: Inc }, { action: Inc }], state: { n: 2 } }";
    let report = check(&[start, burst, "{ action: Inc, state: { n: 3 } }"]);
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
}

/// A read that names an action, among what makes it hard to tell whether it was seen.
#[test]
fn what_a_read_shows_is_told_place_by_place() {
    use Actor::{Reader, Service};
    // `Tick` is internal, and changes another place of what is read.
    let model = r#"Init == v = <<[st |-> "open", n |-> 0], [st |-> "open", n |-> 0]>>
Approve == v[1].st = "open" /\ v' = [v EXCEPT ![1].st = "approved"]
Tick == v[2].n = 0 /\ v' = [v EXCEPT ![2].n = 1]
Reopen == v[1].st = "approved" /\ v' = [v EXCEPT ![1].st = "open"]
Next == Approve \/ Tick \/ Reopen"#;
    let place = |st: &str, n: u8| match st {
        "" => format!("{{ n: {n}, \"...\": 0 }}"),
        st => format!("{{ st: {st}, n: {n} }}"),
    };
    let state = |a: String, b: String| format!("state: {{ v: [{a}, {b}] }}");
    let check = |trace: &[(Actor, String)]| {
        let trace: Vec<_> = trace.iter().map(|(by, o)| (*by, o.as_str())).collect();
        check_small(model, &["Tick", "Reopen"], &trace)
    };
    let approve = |state: String| format!("{{ action: Approve, {state} }}");
    let start = (Reader, state(place("open", 0), place("open", 0)));
    // Only the tick was read: what changed next to it was not.
    let blind = approve(state(place("", 0), place("", 1)));
    let report = check(&[start.clone(), (Reader, blind)]);
    assert_eq!(
        report.status,
        FormalStatus::TraceError,
        "{}",
        report.message
    );
    let seen = approve(state(place("approved", 0), place("", 1)));
    let report = check(&[start.clone(), (Reader, seen.clone())]);
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
    // It is the same as before, though the observation before says more.
    let again =
        approve(r#"state: { v: { "1": { st: approved, "...": 0 }, "...": 0 } }"#.to_string());
    let before = (Reader, state(place("approved", 0), place("open", 1)));
    let report = check(&[start, (Service, seen), before, (Reader, again)]);
    assert_eq!(
        report.status,
        FormalStatus::TraceError,
        "{}",
        report.message
    );

    // A listed action that a read found late does not hide what the next one shows.
    let refunded =
        r#"{ action: Refund, params: [t1], state: { status: { t1: "REFUNDED", "...": 0 } } }"#;
    let trace = [
        (Reader, WALLET_INIT),
        (Service, OPENED_AND_APPROVED),
        (Reader, APPROVED),
        (Reader, refunded),
    ];
    let report = check_wallet_by(1, &["Approve"], &trace);
    assert_eq!(report.status, FormalStatus::Conforms, "{}", report.message);
    assert_eq!(
        report.covered_actions,
        ["Approve", "OpenAndDebit", "Refund"]
    );

    // Next to a request, a read shows an action only by what the action left.
    let observe = |yaml: &str, actors: &[Actor]| ProjectedObservation {
        actors: actors.to_vec(),
        ..project(yaml, None, &BTreeMap::new(), &BTreeMap::new(), None, None)
    };
    let burst = "burst: [{ action: Approve, params: [t1] }, { action: Refund, params: [t1] }]";
    let refunded = r#"state: { status: { t1: "REFUNDED", "...": 0 } }"#;
    let mut both = observe(&format!("{{ {burst}, {refunded} }}"), &[Reader, Service]);
    for entry in both.burst.iter_mut().flatten() {
        entry.happened = Some(true);
    }
    let start = [observe(WALLET_INIT, &[Reader]), observe(OPENED, &[Service])];
    let trace = [&start[..], &[both]].concat();
    let formal = wallet_formal_spec(FormalMode::Strict);
    let report =
        check_formal_trace(&formal, &wallet_defaults(), &[fixtures_root()], &trace).unwrap();
    assert_eq!(
        report.status,
        FormalStatus::TraceError,
        "{}",
        report.message
    );
}

/// A model of three variables with the invariants in `invariants`, and its formal spec.
/// `Spend` changes `balance`, `Audit` changes `log`, `Annotate` changes `note` (no invariant here
/// reads it), and `Never` cannot fire.
fn risk_model(invariants: &[&str]) -> (FormalSpec, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let module = r#"---- MODULE Risk ----
EXTENDS Integers
VARIABLES balance, note, log
vars == <<balance, note, log>>
Init == balance = 3 /\ note = 0 /\ log = 0
Spend == balance > 0 /\ balance' = balance - 1 /\ UNCHANGED <<note, log>>
Annotate == note' = 1 /\ UNCHANGED <<balance, log>>
Audit == log < 2 /\ log' = log + 1 /\ UNCHANGED <<balance, note>>
Never == balance < 0 /\ UNCHANGED vars
Next == Spend \/ Annotate \/ Audit \/ Never
Spec == Init /\ [][Next]_vars
NonNegative == balance >= 0
Tidy == balance <= 3 /\ log <= 2
Shape == balance \in Int /\ note \in {0, 1} /\ log \in 0..2
Shape2 == balance \in Int /\ log \in 0..2
====
"#;
    std::fs::write(dir.path().join("Risk.tla"), module).unwrap();
    let mut cfg = "SPECIFICATION Spec\n".to_string();
    if !invariants.is_empty() {
        cfg.push_str(&format!("INVARIANTS {}\n", invariants.join(" ")));
    }
    std::fs::write(dir.path().join("Risk.cfg"), cfg).unwrap();
    let mut formal = wallet_formal_spec(FormalMode::Strict);
    formal.spec = "Risk.tla".to_string();
    formal.cfg = None;
    formal.constants = BTreeMap::new();
    formal.invariants = Vec::new();
    formal.hidden = Some(0);
    formal.hidden_actions = Vec::new();
    (formal, dir)
}

#[test]
fn uncovered_actions_are_ranked_by_the_invariants_that_watch_what_they_change() {
    let (formal, dir) = risk_model(&["NonNegative", "Tidy", "Shape"]);
    let roots = [dir.path().to_path_buf()];
    let budget = WitnessBudget::default();
    let (coverage, risk) =
        compute_model_coverage_and_risk(&formal, &wallet_defaults(), &roots, &[], budget).unwrap();

    // The ranking changes nothing about the coverage.
    let plain = compute_model_coverage(&formal, &wallet_defaults(), &roots, &[], budget).unwrap();
    assert_eq!(coverage, plain);
    assert_eq!(coverage.covered_actions.len(), 0);

    let order: Vec<&str> = risk.actions.iter().map(|a| a.action.as_str()).collect();
    assert_eq!(order, ["Spend", "Audit", "Annotate", "Never"]);

    // Three actions fire. NonNegative reads `balance`, which one of them changes (weight 2/3);
    // Tidy reads `balance` and `log`, changed by two (1/3); Shape reads everything, so every
    // action changes something it reads and it weighs nothing.
    assert_eq!(risk.basis.actions_firing, 3);
    let weights: Vec<(&str, usize, f64)> = risk
        .basis
        .invariants
        .iter()
        .map(|i| (i.name.as_str(), i.touched_by, i.weight))
        .collect();
    assert_eq!(
        weights,
        [
            ("NonNegative", 1, 0.667),
            ("Tidy", 2, 0.333),
            ("Shape", 3, 0.0)
        ]
    );
    assert!(risk.basis.ignored.is_empty());

    let spend = &risk.actions[0];
    assert_eq!(spend.kind, GapKind::WriteSpec);
    assert_eq!(spend.score, 1.0);
    assert_eq!(spend.guarded_by, ["NonNegative", "Tidy"]);
    assert_eq!(spend.changes, ["balance"]);
    assert_eq!(spend.witness_steps, Some(1));
    assert!(
        spend.next_step.contains("Init -> Spend"),
        "{}",
        spend.next_step
    );

    let audit = &risk.actions[1];
    assert_eq!(
        (audit.score, audit.guarded_by.as_slice()),
        (0.333, ["Tidy".to_string()].as_slice())
    );

    // Only a type check reads `note`, and it weighs nothing.
    let annotate = &risk.actions[2];
    assert_eq!(annotate.score, 0.0);
    assert!(
        annotate.reason.contains("no invariant reads them"),
        "{}",
        annotate.reason
    );

    // What cannot be fired comes last, and says to look at the model.
    let never = &risk.actions[3];
    assert_eq!(never.kind, GapKind::ReviewModel);
    assert!(never.next_step.starts_with("review the model"));
}

#[test]
fn a_check_that_reads_almost_every_variable_weighs_less_than_a_sharp_invariant() {
    // `Shape2` reads two of the three variables, as a type check that leaves one out would.
    let (formal, dir) = risk_model(&["NonNegative", "Shape2"]);
    let roots = [dir.path().to_path_buf()];
    let (_, risk) = compute_model_coverage_and_risk(
        &formal,
        &wallet_defaults(),
        &roots,
        &[],
        WitnessBudget::default(),
    )
    .unwrap();
    let weight = |name: &str| {
        risk.basis
            .invariants
            .iter()
            .find(|i| i.name == name)
            .unwrap()
            .weight
    };
    assert!(weight("Shape2") < weight("NonNegative"));
    // No name and no count of variables decides it: only how many actions touch what it reads.
    assert_eq!((weight("Shape2"), weight("NonNegative")), (0.333, 0.667));
}

#[test]
fn without_any_risk_signal_the_order_is_the_shortest_path_then_the_name() {
    // The only invariant reads every variable, so every action touches it and it weighs nothing.
    let (formal, dir) = risk_model(&["Shape"]);
    let roots = [dir.path().to_path_buf()];
    let (_, risk) = compute_model_coverage_and_risk(
        &formal,
        &wallet_defaults(),
        &roots,
        &[],
        WitnessBudget::default(),
    )
    .unwrap();
    assert!(risk.basis.invariants.iter().all(|i| i.weight == 0.0));
    assert!(risk.actions.iter().all(|a| a.score == 0.0));
    let order: Vec<&str> = risk.actions.iter().map(|a| a.action.as_str()).collect();
    assert_eq!(order, ["Annotate", "Audit", "Spend", "Never"]);
    assert!(risk.actions[2].reason.contains("no invariant reads them"));
}
