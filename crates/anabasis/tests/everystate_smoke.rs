//! Smoke test verifying that `anabasis-everystate` (`everystate::conform`) stays
//! linked and usable from `anabasis` after the v1 -> v2 cut, including partial
//! function matching (`REST_KEY = "..."`), hidden steps, witness extraction, and
//! mismatch diagnostics.

use std::cell::RefCell;
use std::rc::Rc;

use everystate::cfg::parse_config;
use everystate::cli::file_resolver;
use everystate::conform::{ConformOptions, REST_KEY, check_trace};
use everystate::host::{Host, HostRef};
use everystate::model::build_model;

const SPEC: &str = r#"---- MODULE WalletSmoke ----
EXTENDS Integers

CONSTANTS Txs

VARIABLES available, status

Init ==
    /\ available = 5
    /\ status = [t \in Txs |-> "NONE"]

Open(t) ==
    /\ status[t] = "NONE"
    /\ available >= 2
    /\ available' = available - 2
    /\ status' = [status EXCEPT ![t] = "PROCESSING"]

Settle(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "APPROVED"]
    /\ UNCHANGED available

Next == \E t \in Txs : Open(t) \/ Settle(t)

Spec == Init /\ [][Next]_<<available, status>>

AvailableNeverNegative == available >= 0
====
"#;

const CFG: &str = r#"SPECIFICATION Spec
CONSTANTS
    Txs = {"t1", "t2"}
INVARIANT AvailableNeverNegative
"#;

struct MemHost;

impl Host for MemHost {
    fn read_file(&self, path: &str) -> Result<Vec<u8>, String> {
        match path.rsplit('/').next() {
            Some("WalletSmoke.tla") => Ok(SPEC.as_bytes().to_vec()),
            Some("WalletSmoke.cfg") => Ok(CFG.as_bytes().to_vec()),
            _ => Err(format!("not found: {path}")),
        }
    }
    fn write_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
        Err(path.to_owned())
    }
    fn append_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
        Err(path.to_owned())
    }
    fn exists(&self, path: &str) -> bool {
        matches!(
            path.rsplit('/').next(),
            Some("WalletSmoke.tla" | "WalletSmoke.cfg")
        )
    }
    fn env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    fn exec(
        &self,
        _: &[String],
        _: Option<&[(String, String)]>,
    ) -> Result<(i32, String, String), String> {
        Err("disabled".to_owned())
    }
    fn print(&self, _: &str) {}
    fn now_ms(&self) -> f64 {
        0.0
    }
}

#[test]
fn everystate_conform_checks_partial_trace_and_detects_mismatch() {
    let (conforms_status, witness_len, mismatch_status) = everystate::arena::run(|| {
        let host: HostRef = Rc::new(MemHost);
        let cfg = parse_config(CFG).expect("parse cfg");
        let resolve = file_resolver(
            host.clone(),
            vec![".".into()],
            Rc::new(RefCell::new(vec![])),
        );
        let model = build_model("WalletSmoke", resolve, &cfg, host).expect("build model");

        // Uses REST_KEY ("...") to leave "t2" unconstrained while checking "t1".
        let valid_trace = format!(
            concat!(
                "{{\"state\":{{\"available\":5,\"status\":{{\"t1\":\"NONE\",\"{rest}\":0}}}}}}\n",
                "{{\"action\":\"Open\",\"params\":[\"t1\"],\"state\":{{\"available\":3,\"status\":{{\"t1\":\"PROCESSING\",\"{rest}\":0}}}}}}\n",
                "{{\"action\":\"Settle\",\"params\":[\"t1\"],\"state\":{{\"available\":3,\"status\":{{\"t1\":\"APPROVED\",\"{rest}\":0}}}}}}\n",
            ),
            rest = REST_KEY
        );

        let opts = ConformOptions {
            hidden: 2,
            hidden_actions: None,
            reads: Vec::new(),
            stutter: true,
            limit: 10_000,
            behavior: true,
            constraints: true,
        };
        let ok = check_trace(&model, &valid_trace, &opts);
        let witness_len = ok.behavior.as_ref().map_or(0, Vec::len);

        // Jumping directly from NONE to APPROVED without Open violates the spec.
        let bad_trace = format!(
            concat!(
                "{{\"state\":{{\"available\":5,\"status\":{{\"t1\":\"NONE\",\"{rest}\":0}}}}}}\n",
                "{{\"action\":\"Settle\",\"params\":[\"t1\"],\"state\":{{\"available\":5,\"status\":{{\"t1\":\"APPROVED\",\"{rest}\":0}}}}}}\n",
            ),
            rest = REST_KEY
        );
        let bad = check_trace(
            &model,
            &bad_trace,
            &ConformOptions {
                hidden: 0,
                hidden_actions: None,
                reads: Vec::new(),
                stutter: false,
                limit: 10_000,
                behavior: true,
                constraints: true,
            },
        );

        (ok.status, witness_len, bad.status)
    });

    assert_eq!(conforms_status, "conforms");
    assert_eq!(witness_len, 3);
    assert_eq!(mismatch_status, "mismatch");
}

#[test]
fn cli_binary_reports_version_and_maps_bad_args_to_exit_3() {
    let bin = env!("CARGO_BIN_EXE_anabasis");

    let ver = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(ver.status.success());
    let stdout = String::from_utf8_lossy(&ver.stdout);
    assert!(
        stdout.starts_with("anabasis "),
        "unexpected --version output: {stdout:?}"
    );

    let bad = std::process::Command::new(bin)
        .arg("--definitely-unknown-flag")
        .output()
        .expect("run bad flag");
    assert_eq!(bad.status.code(), Some(3));
}
