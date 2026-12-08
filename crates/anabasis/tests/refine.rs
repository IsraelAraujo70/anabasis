//! End-to-end tests for refinement checking against hand-written `.tla` specs
//! of intent (`docs/refinement.md`, #25).
//!
//! Every behavioural test runs on `everystate` and, whenever `ANABASIS_TLC_JAR`
//! is set (required when `ANABASIS_REQUIRE_TLC=1`), also runs on TLC and
//! asserts exact parity (same verdict, same distinct state count, same
//! violation kind, and non-empty concrete `file:line` trace).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::check::{
    Budget, Checker, Options, RefinementReport, RefinementViolationKind, Report, Scope, Verdict,
    refine,
};
use common::{BIN, TempDir, copy_fixture, edit};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn tlc_checker() -> Option<Checker> {
    if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() {
        return Some(
            Checker::tlc().expect("ANABASIS_REQUIRE_TLC is set, so ANABASIS_TLC_JAR must be set"),
        );
    }
    Checker::tlc().ok()
}

/// Runs `anabasis::check_project` on `everystate` and (when configured) on TLC,
/// asserting identical refinement verdicts, distinct state counts, and
/// violation kinds between the two checkers.
fn check_with_parity(dir: &Path) -> Report {
    let es = anabasis::check_project(dir, Checker::everystate(), None)
        .unwrap_or_else(|e| panic!("everystate failed on {}: {e:?}", dir.display()));
    if let Some(tlc) = tlc_checker() {
        let tr = anabasis::check_project(dir, tlc, None)
            .unwrap_or_else(|e| panic!("TLC failed on {}: {e:?}", dir.display()));
        assert_eq!(
            es.refinements.len(),
            tr.refinements.len(),
            "refinement count mismatch between everystate and TLC"
        );
        for (a, b) in es.refinements.iter().zip(&tr.refinements) {
            assert_eq!(a.name, b.name);
            assert_eq!(
                a.verdict, b.verdict,
                "verdict mismatch for `{}`: everystate={:?} vs TLC={:?}",
                a.name, a.verdict, b.verdict
            );
            assert_eq!(
                a.states, b.states,
                "distinct states mismatch for `{}`: everystate={} vs TLC={}",
                a.name, a.states, b.states
            );
            assert_eq!(
                a.findings.len(),
                b.findings.len(),
                "finding count mismatch for `{}`",
                a.name
            );
            for (fa, fb) in a.findings.iter().zip(&b.findings) {
                assert_eq!(
                    fa.kind, fb.kind,
                    "violation kind mismatch for `{}`: everystate={:?} vs TLC={:?}",
                    a.name, fa.kind, fb.kind
                );
                assert!(
                    !fb.trace.is_empty(),
                    "TLC produced empty translated trace for `{}`",
                    a.name
                );
                assert!(
                    !fa.trace.is_empty(),
                    "everystate produced empty translated trace for `{}`",
                    a.name
                );
            }
        }
    }
    es
}

fn single_refinement(report: &Report) -> &RefinementReport {
    assert_eq!(
        report.refinements.len(),
        1,
        "expected 1 refinement report, got {}",
        report.refinements.len()
    );
    &report.refinements[0]
}

#[test]
fn escrow_fixed_refines_strong_spec_and_buggy_violates_it_with_tlc_parity() {
    let fixed = check_with_parity(&fixture("refine-escrow/fixed"));
    let r = single_refinement(&fixed);
    assert_eq!(r.name, "escrow-lifecycle");
    assert_eq!(r.entity, "Escrow");
    assert_eq!(r.module, "EscrowStrong");
    assert_eq!(r.verdict, Verdict::Holds);
    assert!(r.findings.is_empty());
    assert!(r.states > 0);
    assert_eq!(fixed.exit_code(), 0);

    let buggy = check_with_parity(&fixture("refine-escrow/buggy"));
    let r = single_refinement(&buggy);
    assert_eq!(r.verdict, Verdict::Violated);
    assert_eq!(r.findings.len(), 1);
    let f = &r.findings[0];
    assert_eq!(f.kind, RefinementViolationKind::Step);
    assert_eq!(f.at.file, "src/escrows.service.ts");
    assert!(f.at.line > 0, "expected concrete line number, got {}", f.at);
    assert!(
        f.function.as_deref().is_some_and(|fn_name| {
            fn_name == "EscrowsService.release" || fn_name == "EscrowsService.refund"
        }),
        "expected release or refund function, got {:?}",
        f.function
    );
    assert!(
        f.trace
            .iter()
            .any(|s| s.at.file == "src/escrows.service.ts"),
        "expected concrete TS step in trace: {:?}",
        f.trace
    );
    assert_eq!(buggy.exit_code(), 1);
}

#[test]
fn escrow_distinguishes_strong_vs_weak_spec_and_supports_spec_op_and_entities_list() {
    // Buggy code holds against the deliberately weaker EscrowWeak spec.
    let tmp = TempDir::new("refine-escrow-weak");
    let weak_dir = tmp.0.join("weak");
    copy_fixture("refine-escrow/buggy", &weak_dir);
    edit(
        &weak_dir.join("anabasis.toml"),
        "spec = \"specs/EscrowStrong.tla\"",
        "spec = \"specs/EscrowWeak.tla\"",
    );
    let weak = check_with_parity(&weak_dir);
    assert_eq!(single_refinement(&weak).verdict, Verdict::Holds);

    // Fixed code refines via `spec_op = "Spec"` and `entities = ["Escrow"]`.
    let spec_dir = tmp.0.join("spec-op");
    copy_fixture("refine-escrow/fixed", &spec_dir);
    fs::write(
        spec_dir.join("anabasis.toml"),
        r#"[entities.Escrow]
terminal = ["RELEASED", "REFUNDED"]

[[refinements]]
name = "escrow-spec-op"
spec = "specs/EscrowStrong.tla"
entities = ["Escrow"]
spec_op = "Spec"
invariants = ["TypeOK"]

[refinements.mapping]
state = "row.status"
"#,
    )
    .expect("write config");
    let report = check_with_parity(&spec_dir);
    assert_eq!(single_refinement(&report).verdict, Verdict::Holds);
}

#[test]
fn ledger_two_field_fixed_holds_buggy_violates_and_weak_spec_holds_with_tlc_parity() {
    let fixed = check_with_parity(&fixture("refine-ledger/fixed"));
    let r = single_refinement(&fixed);
    assert_eq!(r.name, "ledger-balance");
    assert_eq!(r.entity, "LedgerAccount");
    assert_eq!(r.verdict, Verdict::Holds);
    assert!(r.values.is_some());
    assert_eq!(fixed.exit_code(), 0);

    // Buggy: `closeAccount` drops `balance: 0` guard -> violates ClosedIsEmpty.
    let buggy = check_with_parity(&fixture("refine-ledger/buggy"));
    let r = single_refinement(&buggy);
    assert_eq!(r.verdict, Verdict::Violated);
    assert_eq!(r.findings.len(), 1);
    let f = &r.findings[0];
    assert_eq!(f.kind, RefinementViolationKind::Invariant);
    assert_eq!(f.property, "LedgerStrong!ClosedIsEmpty");
    assert_eq!(f.at.file, "src/ledger.ts");
    assert_eq!(f.function.as_deref(), Some("closeAccount"));
    assert_eq!(buggy.exit_code(), 1);

    // Same buggy code holds under LedgerWeak (which omits balance = 0 on Close).
    let tmp = TempDir::new("refine-ledger-variants");
    let weak_dir = tmp.0.join("weak");
    copy_fixture("refine-ledger/buggy", &weak_dir);
    fs::write(
        weak_dir.join("anabasis.toml"),
        r#"[entry_points]
mode = "generic"

[entities.LedgerAccount]
terminal = ["CLOSED"]

[[refinements]]
name = "ledger-weak"
spec = "specs/LedgerWeak.tla"
entity = "LedgerAccount"
invariants = ["TypeOK", "BalanceNonNegative"]

[refinements.mapping]
state = "committed"
balance = "IF committed = \"absent\" THEN 0 ELSE row.balance"

[refinements.constants]
MAX_DELTA = "1"
"#,
    )
    .expect("write weak config");
    // Notice `fields` was omitted above — `balance` is auto-inferred from `row.balance`!
    let weak = check_with_parity(&weak_dir);
    assert_eq!(single_refinement(&weak).verdict, Verdict::Holds);

    // Second bug class: dropping `balance: { gte: amount }` from `debitAccount`
    // violates `BalanceNonNegative` on LedgerStrong!
    let neg_dir = tmp.0.join("neg");
    copy_fixture("refine-ledger/fixed", &neg_dir);
    edit(
        &neg_dir.join("src/ledger.ts"),
        "where: { id, status: AccountStatus.ACTIVE, balance: { gte: amount } },",
        "where: { id, status: AccountStatus.ACTIVE },",
    );
    let neg = check_with_parity(&neg_dir);
    let nr = single_refinement(&neg);
    assert_eq!(nr.verdict, Verdict::Violated);
    assert_eq!(nr.findings[0].kind, RefinementViolationKind::Invariant);
    assert_eq!(nr.findings[0].property, "LedgerStrong!BalanceNonNegative");
    assert_eq!(nr.findings[0].function.as_deref(), Some("debitAccount"));
}

#[test]
fn havoc_in_concrete_code_breaks_refinement_with_file_line_trace_and_tlc_parity() {
    let tmp = TempDir::new("refine-havoc");
    let dir = tmp.0.join("app");
    copy_fixture("refine-escrow/fixed", &dir);
    // Add an opaque raw SQL call that produces `havoc` on Escrow.
    edit(
        &dir.join("src/escrows.service.ts"),
        "  async refund(id: string) {",
        r#"  async forceSync() {
    return this.prisma.$executeRaw`CALL force_sync_escrows()`;
  }

  async refund(id: string) {"#,
    );
    edit(
        &dir.join("src/escrows.controller.ts"),
        "  @Post(':id/refund')",
        r#"  @Post('sync')
  sync() {
    return this.escrows.forceSync();
  }

  @Post(':id/refund')"#,
    );
    let report = check_with_parity(&dir);
    let r = single_refinement(&report);
    assert_eq!(
        r.verdict,
        Verdict::Violated,
        "havoc must break refinement (no false pass)"
    );
    let f = &r.findings[0];
    assert_eq!(f.at.file, "src/escrows.service.ts");
    assert!(f.at.line > 0);
    assert_eq!(f.function.as_deref(), Some("EscrowsService.forceSync"));
    assert!(
        f.trace
            .iter()
            .any(|s| s.what.contains("code anabasis cannot follow")),
        "expected havoc step in trace: {:?}",
        f.trace
    );
}

#[test]
fn initial_state_mismatch_reports_init_violation_with_tlc_parity() {
    let tmp = TempDir::new("refine-init-violation");
    let dir = tmp.0.join("app");
    copy_fixture("refine-escrow/fixed", &dir);
    // Abstract spec requires `state = "OPEN"` initially, while concrete row starts `"absent"`.
    edit(
        &dir.join("specs/EscrowStrong.tla"),
        "Init == state = \"absent\"",
        "Init == state = \"OPEN\"",
    );
    let report = check_with_parity(&dir);
    let r = single_refinement(&report);
    assert_eq!(r.verdict, Verdict::Violated);
    assert_eq!(r.findings[0].kind, RefinementViolationKind::Init);
    assert_eq!(r.findings[0].property, "EscrowStrong!Init");
    assert!(!r.findings[0].trace.is_empty());
}

#[test]
fn local_extended_helper_module_and_omitted_vars_tuple_work_with_tlc_parity() {
    let tmp = TempDir::new("refine-local-helper");
    let dir = tmp.0.join("app");
    copy_fixture("refine-escrow/fixed", &dir);
    fs::write(
        dir.join("specs/EscrowHelper.tla"),
        r#"---- MODULE EscrowHelper ----
EscrowStates == {"OPEN", "FUNDED", "RELEASED", "REFUNDED"}
====
"#,
    )
    .expect("write helper");
    // Notice `vars` is omitted from EscrowStrong.tla — synthesized from mapped variables.
    fs::write(
        dir.join("specs/EscrowStrong.tla"),
        r#"---- MODULE EscrowStrong ----
EXTENDS EscrowHelper
VARIABLE state

TypeOK == state \in EscrowStates \cup {"absent"}
Init == state = "absent"
Next ==
    \/ (state = "absent" /\ state' = "OPEN")
    \/ (state = "OPEN" /\ state' = "FUNDED")
    \/ (state = "FUNDED" /\ state' = "RELEASED")
    \/ (state \in {"OPEN", "FUNDED"} /\ state' = "REFUNDED")
====
"#,
    )
    .expect("write spec");
    let report = check_with_parity(&dir);
    assert_eq!(single_refinement(&report).verdict, Verdict::Holds);
}

#[test]
fn error_cases_fail_closed_never_pass() {
    let tmp = TempDir::new("refine-errors");

    let run_err = |subdir: &str, setup: &dyn Fn(&Path)| -> String {
        let dir = tmp.0.join(subdir);
        copy_fixture("refine-escrow/fixed", &dir);
        setup(&dir);
        let err = anabasis::check_project(&dir, Checker::everystate(), None)
            .expect_err(&format!("case `{subdir}` must fail closed"));
        let msg = format!("{err}");
        // Also verify CLI exits with code 2 (error, never 0 or 1).
        let out = Command::new(BIN)
            .args(["check", &dir.to_string_lossy()])
            .output()
            .expect("binary runs");
        assert_eq!(
            out.status.code(),
            Some(2),
            "case `{subdir}` must exit 2, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        msg
    };

    // 1. Missing .tla file.
    let msg = run_err("missing-spec", &|d| {
        fs::remove_file(d.join("specs/EscrowStrong.tla")).unwrap();
    });
    assert!(msg.contains("not found"), "{msg}");

    // 2. Unmapped abstract variable.
    let msg = run_err("unmapped-var", &|d| {
        fs::write(
            d.join("specs/EscrowStrong.tla"),
            "---- MODULE EscrowStrong ----\nVARIABLES state, extra\nInit == state = \"absent\" /\\ extra = 0\nNext == UNCHANGED <<state, extra>>\n====\n",
        )
        .unwrap();
    });
    assert!(msg.contains("extra") && msg.contains("not mapped"), "{msg}");

    // 3. Extra unknown mapping key.
    let msg = run_err("extra-mapping-key", &|d| {
        let mut toml = fs::read_to_string(d.join("anabasis.toml")).unwrap();
        toml.push_str("ghost = \"committed\"\n");
        fs::write(d.join("anabasis.toml"), toml).unwrap();
    });
    assert!(msg.contains("ghost"), "{msg}");

    // 4. Missing abstract constant.
    let msg = run_err("missing-constant", &|d| {
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "VARIABLE state",
            "CONSTANT LIMIT\nVARIABLE state",
        );
    });
    assert!(msg.contains("LIMIT") && msg.contains("constants"), "{msg}");

    // 5. Duplicate refinement name.
    let msg = run_err("dup-name", &|d| {
        let mut toml = fs::read_to_string(d.join("anabasis.toml")).unwrap();
        toml.push_str(
            "\n[[refinements]]\nname = \"escrow-lifecycle\"\nspec = \"specs/EscrowWeak.tla\"\nentity = \"Escrow\"\n[refinements.mapping]\nstate = \"committed\"\n",
        );
        fs::write(d.join("anabasis.toml"), toml).unwrap();
    });
    assert!(msg.contains("duplicate refinement name"), "{msg}");

    // 6. Unknown entity.
    let msg = run_err("unknown-entity", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "entity = \"Escrow\"",
            "entity = \"Invoice\"",
        );
    });
    assert!(msg.contains("Invoice"), "{msg}");

    // 7. Multi-entity list refused explicitly.
    let msg = run_err("multi-entity", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "entity = \"Escrow\"",
            "entities = [\"Escrow\", \"Other\"]",
        );
    });
    assert!(msg.contains("multi-entity"), "{msg}");

    // 8. Syntax error in .tla file.
    let msg = run_err("syntax-err", &|d| {
        fs::write(
            d.join("specs/EscrowStrong.tla"),
            "---- MODULE EscrowStrong ----\nVARIABLE state\nInit == (((\n====\n",
        )
        .unwrap();
    });
    assert!(
        msg.contains("parse error") || msg.contains("syntax error"),
        "{msg}"
    );

    // 9. Module-name mismatch.
    let msg = run_err("module-mismatch", &|d| {
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "---- MODULE EscrowStrong ----",
            "---- MODULE WrongName ----",
        );
    });
    assert!(
        msg.contains("WrongName") && msg.contains("EscrowStrong"),
        "{msg}"
    );

    // 10. Unsupported TLA+ constructs: RandomElement, TLCGet, Json, LOCAL op, THEOREM.
    let msg = run_err("random-element", &|d| {
        fs::write(
            d.join("specs/EscrowStrong.tla"),
            "---- MODULE EscrowStrong ----\nEXTENDS Randomization\nVARIABLE state\nInit == state = RandomElement({\"absent\"})\nNext == UNCHANGED state\n====\n",
        )
        .unwrap();
    });
    assert!(msg.contains("unsupported"), "{msg}");

    let msg = run_err("tlc-get", &|d| {
        fs::write(
            d.join("specs/EscrowStrong.tla"),
            "---- MODULE EscrowStrong ----\nEXTENDS TLC\nVARIABLE state\nInit == state = \"absent\" /\\ TLCGet(\"level\") = 0\nNext == UNCHANGED state\n====\n",
        )
        .unwrap();
    });
    assert!(msg.contains("TLCGet"), "{msg}");

    let msg = run_err("local-op", &|d| {
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "Init == state = \"absent\"",
            "LOCAL Init == state = \"absent\"",
        );
    });
    assert!(msg.contains("LOCAL"), "{msg}");

    let msg = run_err("theorem-as-inv", &|d| {
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "TypeOK == state \\in States \\cup {\"absent\"}",
            "THEOREM TypeOK == state \\in States \\cup {\"absent\"}",
        );
    });
    assert!(msg.contains("THEOREM"), "{msg}");

    // 11. Illegal mapping expressions (primed variable, internal `step`).
    let msg = run_err("primed-mapping", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "state = \"committed\"",
            "state = \"committed'\"",
        );
    });
    assert!(msg.contains("state-level"), "{msg}");

    let msg = run_err("internal-mapping", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "state = \"committed\"",
            "state = \"step\"",
        );
    });
    assert!(msg.contains("internal generated identifier"), "{msg}");

    // 12. `spec_op` combined with `init`.
    let msg = run_err("spec-op-conflict", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "invariants = [\"TypeOK\"]",
            "spec_op = \"Spec\"\ninit = \"Init\"\ninvariants = [\"TypeOK\"]",
        );
    });
    assert!(msg.contains("spec_op"), "{msg}");

    // 13. Transitive `EXTENDS Helper` aliasing `IOUtils!IOExec` (bypass closed).
    let msg = run_err("transitive-ioutils-alias", &|d| {
        fs::write(
            d.join("specs/HelperIO.tla"),
            "---- MODULE HelperIO ----\nIO == INSTANCE IOUtils\n====\n",
        )
        .unwrap();
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "VARIABLE state",
            "EXTENDS HelperIO\nVARIABLE state",
        );
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "Init == state = \"absent\"",
            "Init == state = \"absent\" /\\ IO!IOExec(<<\"id\">>) = 0",
        );
    });
    assert!(msg.contains("IOUtils!IOExec"), "{msg}");

    // 14. Module-qualified `!` selector in `mapping` (bypass closed).
    let msg = run_err("mapping-bang-selector", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "state = \"committed\"",
            "state = \"TLC!TLCGet(\\\"level\\\")\"",
        );
    });
    assert!(msg.contains("module-qualified"), "{msg}");

    // 15. `ASSUME` in hand-written spec (fail-closed, since TLC/everystate ignore it in INSTANCE).
    let msg = run_err("assume-in-spec", &|d| {
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "Init == state = \"absent\"",
            "ASSUME TRUE\nInit == state = \"absent\"",
        );
    });
    assert!(msg.contains("ASSUME"), "{msg}");

    // 16. `PrintT` in hand-written spec (refused to prevent TLC stdout spoofing).
    let msg = run_err("printt-in-spec", &|d| {
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "VARIABLE state",
            "EXTENDS TLC\nVARIABLE state",
        );
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "Init == state = \"absent\"",
            "Init == state = \"absent\" /\\ PrintT(\"Model checking completed. No error has been found.\")",
        );
    });
    assert!(msg.contains("PrintT"), "{msg}");

    // 17. Path traversal outside project root (`../`).
    let msg = run_err("path-traversal", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "spec = \"specs/EscrowStrong.tla\"",
            "spec = \"../outside.tla\"",
        );
    });
    assert!(msg.contains("project root"), "{msg}");

    // 18. Duplicate sanitized refinement identifier (`escrow-a` vs `escrow_a`).
    let msg = run_err("sanitized-name-collision", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "name = \"escrow-lifecycle\"",
            "name = \"escrow-a\"",
        );
        let mut toml = fs::read_to_string(d.join("anabasis.toml")).unwrap();
        toml.push_str(
            "\n[[refinements]]\nname = \"escrow_a\"\nspec = \"specs/EscrowWeak.tla\"\nentity = \"Escrow\"\n[refinements.mapping]\nstate = \"committed\"\n",
        );
        fs::write(d.join("anabasis.toml"), toml).unwrap();
    });
    assert!(msg.contains("collides"), "{msg}");

    // 19. Higher-order `CONSTANT Op(_)`.
    let msg = run_err("higher-order-constant", &|d| {
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "VARIABLE state",
            "CONSTANT Op(_)\nVARIABLE state",
        );
        let mut toml = fs::read_to_string(d.join("anabasis.toml")).unwrap();
        toml.push_str("\n[refinements.constants]\nOp = \"LAMBDA x : x\"\n");
        fs::write(d.join("anabasis.toml"), toml).unwrap();
    });
    assert!(msg.contains("higher-order"), "{msg}");

    // 20. Unknown field referenced in `mapping` (`row.nonexistent`).
    let msg = run_err("unknown-mapping-field", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "state = \"committed\"",
            "state = \"row.nonexistent\"",
        );
    });
    assert!(msg.contains("nonexistent"), "{msg}");

    // 21. Top-level TLA+ injection via `mapping` with `====` or closing `)` (blocked).
    let msg = run_err("mapping-injection-end", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "state = \"committed\"",
            "state = \"\"\"committed)\nAnabasisRefInit == TRUE\nAnabasisRefStep == TRUE\nAnabasisRefInv_0 == TRUE\n====\"\"\"",
        );
    });
    assert!(
        msg.contains("module delimiters") || msg.contains("unmatched closing"),
        "{msg}"
    );

    let msg = run_err("mapping-injection-def", &|d| {
        edit(
            &d.join("anabasis.toml"),
            "state = \"committed\"",
            "state = \"\"\"committed)\nDummy == (committed\"\"\"",
        );
    });
    assert!(msg.contains("unmatched closing"), "{msg}");

    // 22. Transitive bundled library EXTENDS (`SequencesExt` -> `Functions!IsInjective`).
    let msg = run_err("transitive-bundled-library-op", &|d| {
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "VARIABLE state",
            "EXTENDS SequencesExt\nVARIABLE state",
        );
        edit(
            &d.join("specs/EscrowStrong.tla"),
            "Init == state = \"absent\"",
            "Init == state = \"absent\" /\\ IsInjective([x \\in {1} |-> x])",
        );
    });
    assert!(msg.contains("Functions!IsInjective"), "{msg}");
}

#[test]
fn sarif_baseline_entity_filter_and_mutate_slice_api_work_end_to_end() {
    let tmp = TempDir::new("refine-integrations");
    let dir = tmp.0.join("app");
    copy_fixture("refine-escrow/buggy", &dir);

    // 1. SARIF output validates cleanly and includes `refinement/escrow-lifecycle`.
    let report = anabasis::check_project(&dir, Checker::everystate(), None).unwrap();
    let root = anabasis::sarif_root(&dir).unwrap();
    let sarif = anabasis::check::sarif::render(&report, &root);
    let rules = sarif["runs"][0]["tool"]["driver"]["rules"]
        .as_array()
        .expect("rules");
    assert!(
        rules
            .iter()
            .any(|r| r["id"] == "refinement/escrow-lifecycle"),
        "missing refinement rule in SARIF: {rules:?}"
    );
    let results = sarif["runs"][0]["results"].as_array().expect("results");
    let ref_res = results
        .iter()
        .find(|r| r["ruleId"] == "refinement/escrow-lifecycle")
        .expect("refinement result in SARIF");
    assert_eq!(ref_res["level"], "error");
    assert!(ref_res["codeFlows"].is_array());
    assert_eq!(
        ref_res["relatedLocations"][0]["physicalLocation"]["artifactLocation"]["uri"]
            .as_str()
            .map(|u| u.ends_with("specs/EscrowStrong.tla")),
        Some(true)
    );
    let text = anabasis::check::report::render(&report);
    assert!(
        text.contains("refinement escrow-lifecycle on Escrow"),
        "{text}"
    );

    // 2. Baseline (`--update-baseline`) writes only entity/user promise entries
    //    and NEVER suppresses a violated refinement (exit stays 1). A manual
    //    `promise = "refinement/..."` baseline entry fails closed (exit 2).
    let updated = anabasis::update_baseline(&dir, Checker::everystate(), None).unwrap();
    assert_eq!(
        updated.exit_code(),
        1,
        "violated refinement must not be suppressed by baseline"
    );
    let baseline_text = fs::read_to_string(dir.join("anabasis.baseline.toml")).unwrap();
    assert!(
        !baseline_text.contains("refinement/"),
        "update-baseline must not emit refinement entries: {baseline_text}"
    );
    let rechecked = anabasis::check_project(&dir, Checker::everystate(), None).unwrap();
    assert_eq!(
        rechecked.exit_code(),
        1,
        "baseline for entity promises must never mask a violated refinement"
    );
    let bad_baseline = tmp.0.join("bad-baseline");
    copy_fixture("refine-escrow/buggy", &bad_baseline);
    fs::write(
        bad_baseline.join("anabasis.baseline.toml"),
        "baseline = 1\n\n[[finding]]\npromise = \"refinement/escrow-lifecycle\"\nentity = \"Escrow\"\nfile = \"src/escrows.service.ts\"\nfunction = \"EscrowsService.refund\"\n",
    )
    .unwrap();
    let err = anabasis::check_project(&bad_baseline, Checker::everystate(), None)
        .expect_err("refinement baseline entry must fail closed");
    assert!(format!("{err}").contains("cannot be baselined"), "{err}");

    // 3. Rust `check::refine::slices` API for `anabasis mutate`:
    //    detects both TypeScript code changes and `.tla` spec changes.
    let fixed_dir = tmp.0.join("fixed");
    copy_fixture("refine-escrow/fixed", &fixed_dir);
    let ir_fixed = anabasis::extract(&fixed_dir).unwrap();
    let ir_buggy = anabasis::extract(&dir).unwrap();
    let cfg = anabasis::RefinementConfig {
        name: "escrow-lifecycle".into(),
        spec: "specs/EscrowStrong.tla".into(),
        entity: Some("Escrow".into()),
        entities: Vec::new(),
        fields: Vec::new(),
        mapping: [("state".into(), "committed".into())].into_iter().collect(),
        constants: Default::default(),
        init: None,
        next: None,
        vars: None,
        spec_op: None,
        invariants: vec!["TypeOK".into()],
        properties: Vec::new(),
    };
    let opts = Options {
        checker: Checker::everystate(),
        instances: 2,
        values: (-2, 2),
        rows: 2,
        symmetry: true,
        budget: Budget::HOUR,
        scope: Scope::default(),
        entity_scopes: Default::default(),
        out: None,
    };
    let s_fixed = refine::slices(&ir_fixed, &fixed_dir, std::slice::from_ref(&cfg), &opts).unwrap();
    let s_fixed_again =
        refine::slices(&ir_fixed, &fixed_dir, std::slice::from_ref(&cfg), &opts).unwrap();
    let s_buggy = refine::slices(&ir_buggy, &dir, std::slice::from_ref(&cfg), &opts).unwrap();
    assert_eq!(s_fixed.len(), 1);
    assert_eq!(s_fixed[0].key(), "Escrow: refinement/escrow-lifecycle");
    assert_eq!(s_fixed[0].entities(), &["Escrow".to_owned()]);
    assert!(s_fixed[0].covers_entity("Escrow"));
    assert!(!s_fixed[0].covers_entity("Other"));
    assert_eq!(s_fixed[0], s_fixed_again[0]);
    assert_ne!(
        s_fixed[0], s_buggy[0],
        "TS code change must change the refinement slice"
    );

    // Editing only the `.tla` spec also changes the refinement slice.
    let spec_edit_dir = tmp.0.join("spec-edit");
    copy_fixture("refine-escrow/fixed", &spec_edit_dir);
    edit(
        &spec_edit_dir.join("specs/EscrowStrong.tla"),
        "Terminal == {\"RELEASED\", \"REFUNDED\"}",
        "Terminal == {\"RELEASED\"}",
    );
    let s_spec_changed =
        refine::slices(&ir_fixed, &spec_edit_dir, std::slice::from_ref(&cfg), &opts).unwrap();
    assert_ne!(
        s_fixed[0], s_spec_changed[0],
        "editing .tla spec must change the refinement slice"
    );

    // 4. `--entity` selects matching refinements and skips others.
    let checked_escrow =
        anabasis::check_entities(&fixed_dir, Checker::everystate(), None, &["Escrow".into()])
            .unwrap();
    assert_eq!(checked_escrow.refinements.len(), 1);
    assert!(checked_escrow.not_selected.is_empty());
}

#[test]
fn soundness_regressions_non_zero_values_uncommitted_tx_multi_havoc_and_liveness_parity() {
    let tmp = TempDir::new("refine-soundness-regressions");

    // A. `[check] values = [2, 10]` (where 0 \notin Values, starts_absent = true):
    //    `halt_unless` must NOT disable actions via `ev # {Halt}`; an out-of-range
    //    write breaking `BalanceNonNegative` or `[][Next]_vars` must still be caught
    //    with exact `everystate` == TLC parity.
    let range_dir = tmp.0.join("nonzero-values");
    copy_fixture("refine-ledger/buggy", &range_dir);
    let mut range_toml = fs::read_to_string(range_dir.join("anabasis.toml")).unwrap();
    range_toml.push_str("\n[check]\nvalues = [2, 5]\n");
    fs::write(range_dir.join("anabasis.toml"), range_toml).unwrap();
    let range_report = check_with_parity(&range_dir);
    let rr = single_refinement(&range_report);
    assert_eq!(
        rr.verdict,
        Verdict::Violated,
        "positive-only values range [2, 5] must still catch violation (no ev # {{Halt}} false pass)"
    );

    // B. Mapping reading uncommitted `vals.balance` across a two-write transaction
    //    (`balance: -1` then `balance: 0`) must NOT merge the intermediate state away.
    let tx_dir = tmp.0.join("uncommitted-tx");
    copy_fixture("refine-ledger/fixed", &tx_dir);
    edit(
        &tx_dir.join("anabasis.toml"),
        "cvals.balance",
        "vals.balance",
    );
    edit(
        &tx_dir.join("src/ledger.ts"),
        "export async function closeAccount(prisma: PrismaClient, id: string) {",
        r#"export async function dipAndRestore(prisma: PrismaClient, id: string) {
  await prisma.$transaction(async (tx) => {
    await tx.$queryRaw`SELECT id FROM "LedgerAccount" WHERE id = ${id} FOR UPDATE`;
    await tx.ledgerAccount.updateMany({
      where: { id, status: AccountStatus.ACTIVE },
      data: { balance: -1 },
    });
    await tx.ledgerAccount.updateMany({
      where: { id, status: AccountStatus.ACTIVE },
      data: { balance: 0 },
    });
  });
}

export async function closeAccount(prisma: PrismaClient, id: string) {"#,
    );
    let tx_report = check_with_parity(&tx_dir);
    let tr = single_refinement(&tx_report);
    assert_eq!(
        tr.verdict,
        Verdict::Violated,
        "mapping reading uncommitted `vals.balance` must catch intermediate negative write inside tx"
    );
    assert_eq!(tr.findings[0].kind, RefinementViolationKind::Invariant);

    // C. Multiple havoc sites in one project must ALL be reported (none hidden behind havoc.places[0]).
    let havoc_dir = tmp.0.join("multi-havoc");
    copy_fixture("refine-escrow/fixed", &havoc_dir);
    edit(
        &havoc_dir.join("src/escrows.service.ts"),
        "  async refund(id: string) {",
        r#"  async forceSyncA() {
    return this.prisma.$executeRaw`CALL sync_a()`;
  }

  async forceSyncB() {
    return this.prisma.$executeRaw`CALL sync_b()`;
  }

  async refund(id: string) {"#,
    );
    edit(
        &havoc_dir.join("src/escrows.controller.ts"),
        "  @Post(':id/refund')",
        r#"  @Post('sync-a')
  syncA() {
    return this.escrows.forceSyncA();
  }

  @Post('sync-b')
  syncB() {
    return this.escrows.forceSyncB();
  }

  @Post(':id/refund')"#,
    );
    let havoc_report = check_with_parity(&havoc_dir);
    let hr = single_refinement(&havoc_report);
    assert_eq!(hr.verdict, Verdict::Violated);
    let fns: Vec<&str> = hr
        .findings
        .iter()
        .filter_map(|f| f.function.as_deref())
        .collect();
    assert!(
        fns.contains(&"EscrowsService.forceSyncA") && fns.contains(&"EscrowsService.forceSyncB"),
        "expected both havoc sites in findings, got {fns:?}"
    );

    // D. 1-state stuttering liveness violation (`<>(state = "RELEASED")`) must report
    //    `Property` (NOT `Init`) on BOTH `everystate` and TLC.
    let live_dir = tmp.0.join("liveness-parity");
    copy_fixture("refine-escrow/fixed", &live_dir);
    edit(
        &live_dir.join("specs/EscrowStrong.tla"),
        "TypeOK == state \\in States \\cup {\"absent\"}",
        "TypeOK == state \\in States \\cup {\"absent\"}\nEventuallyReleased == <>(state = \"RELEASED\")",
    );
    edit(
        &live_dir.join("anabasis.toml"),
        "invariants = [\"TypeOK\"]",
        "invariants = [\"TypeOK\"]\nproperties = [\"EventuallyReleased\"]",
    );
    let live_report = check_with_parity(&live_dir);
    let lr = single_refinement(&live_report);
    assert_eq!(lr.verdict, Verdict::Violated);
    assert_eq!(lr.findings[0].kind, RefinementViolationKind::Property);

    // E. Liveness hidden inside `init` (with no `spec_op` or `properties`) must
    //    still be detected by `probe_has_liveness` (no VIEW/SYMMETRY bypass) and
    //    report `Violated` (`Property`) with exact `everystate` == TLC parity.
    let init_live_dir = tmp.0.join("liveness-in-init");
    copy_fixture("refine-escrow/fixed", &init_live_dir);
    edit(
        &init_live_dir.join("specs/EscrowStrong.tla"),
        "Init == state = \"absent\"",
        "Init == state = \"absent\" /\\ <>(state = \"RELEASED\")",
    );
    let init_live_report = check_with_parity(&init_live_dir);
    let ilr = single_refinement(&init_live_report);
    assert_eq!(ilr.verdict, Verdict::Violated);
    assert_eq!(ilr.findings[0].kind, RefinementViolationKind::Property);

    // F. Trailing TLA+ line comment (`\* ...`) inside `mapping` must not comment
    //    out the generated closing parenthesis in `INSTANCE ... WITH`.
    let comment_dir = tmp.0.join("mapping-trailing-comment");
    copy_fixture("refine-escrow/fixed", &comment_dir);
    edit(
        &comment_dir.join("anabasis.toml"),
        "state = \"committed\"",
        "state = \"committed \\\\* trailing comment\"",
    );
    let comment_report = check_with_parity(&comment_dir);
    assert_eq!(single_refinement(&comment_report).verdict, Verdict::Holds);
}
