//! End-to-end tests proving `anabasis mutate` scores hand-written `.tla`
//! refinement specs (`[[refinements]]`, #25 + #165) while preserving every
//! soundness invariant in `docs/stryker.md`.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use anabasis::check::{Checker, RefinementViolationKind, Verdict};
use anabasis::mutate::{self, Edit, Mutant, Operator, Options, Status};
use common::{BIN, TempDir, copy_fixture};
use serde_json::Value;

fn replace_mutant(
    dir: &Path,
    rel_file: &str,
    operator: Operator,
    what: &str,
    needle: &str,
    replacement: &str,
) -> Mutant {
    let text = fs::read_to_string(dir.join(rel_file)).expect("read target source");
    let start = text
        .find(needle)
        .unwrap_or_else(|| panic!("missing {needle:?} in {rel_file}"));
    let prefix = &text[..start];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32 + 1;
    let col = prefix.rsplit('\n').next().unwrap_or("").chars().count() as u32 + 1;
    Mutant {
        operator,
        at: anabasis::ir::Loc {
            file: rel_file.into(),
            line,
            column: col,
        },
        what: what.into(),
        edits: vec![Edit {
            start,
            end: start + needle.len(),
            text: replacement.into(),
        }],
    }
}

#[test]
fn refine_ledger_strong_vs_weak_spec_discriminates_domain_mutant_exclusively_via_tla() {
    let dir = TempDir::new("mutate-refine-ledger");

    // 1. Strong spec (`LedgerStrong.tla`): enforces both `BalanceNonNegative`
    //    and `ClosedIsEmpty` (plus `Close` requires `balance = 0`).
    let strong_dir = dir.0.join("strong");
    copy_fixture("refine-ledger/fixed", &strong_dir);

    let strong = mutate::mutate_project(
        &strong_dir,
        &Options {
            operators: vec![Operator::RelaxConditionalUpdate],
            ..Options::default()
        },
    )
    .expect("mutate strong ledger");

    // Expect the two balance guards (`balance: { gte: amount }` in debitAccount,
    // `balance: 0` in closeAccount). Both must be killed EXCLUSIVELY by the
    // hand-written `.tla` spec (built-in status promises cannot notice them!).
    assert_eq!(strong.score.mutants, 2, "{:#?}", strong.mutants);
    assert_eq!(strong.score.killed, 2, "{:#?}", strong.mutants);
    assert_eq!(strong.score.score, Some(1.0));
    assert_eq!(strong.exit_code(), 0);

    let close_strong = strong
        .mutants
        .iter()
        .find(|o| o.mutant.what.contains("balance: 0"))
        .expect("closeAccount balance: 0 mutant");
    assert_eq!(close_strong.status, Status::Killed, "{close_strong:#?}");
    assert!(
        close_strong
            .covered_by
            .iter()
            .any(|k| k == "LedgerAccount: refinement/ledger-balance"),
        "{close_strong:#?}"
    );
    assert!(
        !close_strong.killed_by.is_empty()
            && close_strong
                .killed_by
                .iter()
                .all(|k| k.promise == "refinement/ledger-balance"),
        "closeAccount balance mutant must be killed EXCLUSIVELY by refinement/ledger-balance: {:#?}",
        close_strong.killed_by
    );
    assert_eq!(
        close_strong.killed_by[0].function.as_deref(),
        Some("closeAccount")
    );
    assert!(close_strong.killed_by[0].kind.is_some());
    assert!(close_strong.killed_by[0].property.is_some());

    let debit_strong = strong
        .mutants
        .iter()
        .find(|o| o.mutant.what.contains("gte: amount"))
        .expect("debitAccount balance guard mutant");
    assert_eq!(debit_strong.status, Status::Killed, "{debit_strong:#?}");
    assert!(
        !debit_strong.killed_by.is_empty()
            && debit_strong
                .killed_by
                .iter()
                .all(|k| k.promise == "refinement/ledger-balance"),
        "debitAccount balance mutant must be killed EXCLUSIVELY by refinement/ledger-balance: {:#?}",
        debit_strong.killed_by
    );
    assert_eq!(
        debit_strong.killed_by[0].function.as_deref(),
        Some("debitAccount")
    );

    // 2. Weak spec (`LedgerWeak.tla`): drops `ClosedIsEmpty` and `balance = 0`
    //    from `Close`, while keeping `BalanceNonNegative`. The `closeAccount`
    //    mutant must now SURVIVE while the `debitAccount` mutant is STILL KILLED!
    let weak_dir = dir.0.join("weak");
    copy_fixture("refine-ledger/fixed", &weak_dir);
    let toml_path = weak_dir.join("anabasis.toml");
    let weak_toml = fs::read_to_string(&toml_path)
        .expect("read toml")
        .replace("specs/LedgerStrong.tla", "specs/LedgerWeak.tla")
        .replace(", \"ClosedIsEmpty\"", "");
    fs::write(&toml_path, weak_toml).expect("write weak toml");

    let weak = mutate::mutate_project(
        &weak_dir,
        &Options {
            operators: vec![Operator::RelaxConditionalUpdate],
            ..Options::default()
        },
    )
    .expect("mutate weak ledger");

    assert_eq!(weak.score.mutants, 2, "{:#?}", weak.mutants);
    assert_eq!(weak.score.killed, 1, "{:#?}", weak.mutants);
    assert_eq!(weak.score.survived, 1, "{:#?}", weak.mutants);
    assert_eq!(weak.score.score, Some(0.5));
    assert_eq!(weak.exit_code(), 1);

    let close_weak = weak
        .mutants
        .iter()
        .find(|o| o.mutant.what.contains("balance: 0"))
        .expect("closeAccount mutant");
    assert_eq!(
        close_weak.status,
        Status::Survived,
        "weak spec must let closeAccount balance: 0 mutant survive: {close_weak:#?}"
    );
    assert!(
        close_weak
            .covered_by
            .iter()
            .any(|k| k == "LedgerAccount: refinement/ledger-balance"),
        "{close_weak:#?}"
    );
    assert!(close_weak.killed_by.is_empty());

    let debit_weak = weak
        .mutants
        .iter()
        .find(|o| o.mutant.what.contains("gte: amount"))
        .expect("debitAccount mutant");
    assert_eq!(debit_weak.status, Status::Killed, "{debit_weak:#?}");
    assert!(
        debit_weak
            .killed_by
            .iter()
            .all(|k| k.promise == "refinement/ledger-balance")
    );

    // 3. No refinement at all (built-in status promises only): neither balance
    //    mutant is killed!
    let builtin_only_dir = dir.0.join("builtin-only");
    copy_fixture("refine-ledger/fixed", &builtin_only_dir);
    fs::write(
        builtin_only_dir.join("anabasis.toml"),
        "[entry_points]\nmode = \"generic\"\n\n[entities.LedgerAccount]\nterminal = [\"CLOSED\"]\n",
    )
    .expect("write builtin-only toml");
    let builtin_only = mutate::mutate_project(
        &builtin_only_dir,
        &Options {
            operators: vec![Operator::RelaxConditionalUpdate],
            ..Options::default()
        },
    )
    .expect("mutate builtin-only ledger");
    assert_eq!(
        builtin_only.score.killed, 0,
        "built-in status promises alone must not kill balance mutants: {:#?}",
        builtin_only.mutants
    );
}

#[test]
fn refine_escrow_strong_vs_weak_spec_and_cli_reports() {
    let dir = TempDir::new("mutate-refine-escrow");

    // Strong spec (`EscrowStrong.tla`): kills `drop-row-lock` and status mutants
    // with `refinement/escrow-lifecycle` included in `killed_by`.
    let strong_dir = dir.0.join("strong");
    copy_fixture("refine-escrow/fixed", &strong_dir);

    let strong_text_out = Command::new(BIN)
        .args(["mutate", "--operator", "drop-row-lock"])
        .arg(&strong_dir)
        .output()
        .expect("run cli text");
    assert_eq!(
        strong_text_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&strong_text_out.stderr)
    );
    let text = String::from_utf8(strong_text_out.stdout).expect("utf8");
    assert!(
        text.contains("refinement/escrow-lifecycle (Escrow)"),
        "expected refinement label in text report:\n{text}"
    );

    let strong_json_out = Command::new(BIN)
        .args(["mutate", "--format", "json", "--operator", "drop-row-lock"])
        .arg(&strong_dir)
        .output()
        .expect("run cli json");
    assert_eq!(strong_json_out.status.code(), Some(0));
    let json: Value = serde_json::from_slice(&strong_json_out.stdout).expect("valid json");
    assert_eq!(json["mutate"], mutate::VERSION);
    let mutants = json["mutants"].as_array().expect("mutants array");
    assert_eq!(mutants.len(), 2);
    for m in mutants {
        assert_eq!(m["status"], "killed");
        let covered = m["covered_by"].as_array().expect("covered_by");
        assert!(
            covered
                .iter()
                .any(|c| c == "Escrow: refinement/escrow-lifecycle"),
            "{m}"
        );
        let kills = m["killed_by"].as_array().expect("killed_by");
        let ref_kill = kills
            .iter()
            .find(|k| k["promise"] == "refinement/escrow-lifecycle")
            .unwrap_or_else(|| panic!("expected refinement kill in {m}"));
        assert_eq!(ref_kill["entity"], "Escrow");
        assert_eq!(ref_kill["kind"], "step");
        assert_eq!(ref_kill["property"], "[][EscrowStrong!Next]_vars");
        assert_eq!(ref_kill["file"], "src/escrows.service.ts");
        assert!(ref_kill.get("opaque").is_none());
    }

    // Weak spec (`EscrowWeak.tla`): allows any state -> state transition, so
    // `refinement/escrow-lifecycle` must NOT kill the lock mutants.
    let weak_dir = dir.0.join("weak");
    copy_fixture("refine-escrow/fixed", &weak_dir);
    let toml_path = weak_dir.join("anabasis.toml");
    let weak_toml = fs::read_to_string(&toml_path)
        .expect("read toml")
        .replace("specs/EscrowStrong.tla", "specs/EscrowWeak.tla");
    fs::write(&toml_path, weak_toml).expect("write weak toml");

    let weak = mutate::mutate_project(
        &weak_dir,
        &Options {
            operators: vec![Operator::DropRowLock],
            ..Options::default()
        },
    )
    .expect("mutate weak escrow");
    assert_eq!(weak.mutants.len(), 2);
    for o in &weak.mutants {
        assert!(
            o.covered_by
                .iter()
                .any(|k| k == "Escrow: refinement/escrow-lifecycle"),
            "{o:#?}"
        );
        assert!(
            o.killed_by
                .iter()
                .all(|k| k.promise != "refinement/escrow-lifecycle"),
            "weak EscrowWeak.tla must not kill lock mutant {}: {:#?}",
            o.id,
            o.killed_by
        );
    }
}

#[test]
fn no_status_enum_entity_scored_exclusively_by_hand_written_tla_spec() {
    let dir = TempDir::new("mutate-refine-no-status");
    let app = dir.0.join("app");
    fs::create_dir_all(app.join("prisma")).expect("prisma");
    fs::create_dir_all(app.join("src")).expect("src");
    fs::create_dir_all(app.join("specs")).expect("specs");

    // Clean-origin `Quota` model: NO `status` enum, NO `anabasis.promises.ts`.
    // The ONLY specification is a hand-written `.tla` refinement!
    fs::write(
        app.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\
         model Quota {\n  id String @id\n  remaining Int @default(2)\n}\n",
    )
    .expect("schema");
    fs::write(
        app.join("src/quota.ts"),
        "import { PrismaClient } from '@prisma/client';\n\
         export async function initQuota(prisma: PrismaClient) {\n\
           return prisma.quota.create({ data: { remaining: 2 } });\n\
         }\n\
         export async function consumeQuota(prisma: PrismaClient, id: string) {\n\
           return prisma.quota.updateMany({\n\
             where: { id, remaining: { gte: 1 } },\n\
             data: { remaining: { decrement: 1 } },\n\
           });\n\
         }\n",
    )
    .expect("quota.ts");
    fs::write(
        app.join("specs/QuotaStrong.tla"),
        "---- MODULE QuotaStrong ----\n\
         EXTENDS Integers\n\
         VARIABLE rem\n\
         vars == <<rem>>\n\
         NonNegative == rem >= 0\n\
         Init == rem = 0\n\
         Create == rem = 0 /\\ rem' = 2\n\
         Consume == rem >= 1 /\\ rem' = rem - 1\n\
         Next == Create \\/ Consume\n\
         ====\n",
    )
    .expect("strong tla");
    fs::write(
        app.join("specs/QuotaWeak.tla"),
        "---- MODULE QuotaWeak ----\n\
         EXTENDS Integers\n\
         VARIABLE rem\n\
         vars == <<rem>>\n\
         Init == rem = 0\n\
         Create == rem = 0 /\\ rem' = 2\n\
         Consume == rem' = rem - 1\n\
         Next == Create \\/ Consume\n\
         ====\n",
    )
    .expect("weak tla");

    // Strong spec: 100% score, killed exclusively by `refinement/quota-spec`.
    fs::write(
        app.join("anabasis.toml"),
        "[entry_points]\nmode = \"generic\"\n\n\
         [[refinements]]\n\
         name = \"quota-spec\"\n\
         spec = \"specs/QuotaStrong.tla\"\n\
         entity = \"Quota\"\n\
         fields = [\"remaining\"]\n\
         invariants = [\"NonNegative\"]\n\
         [refinements.mapping]\n\
         rem = \"IF committed = \\\"absent\\\" THEN 0 ELSE cvals.remaining\"\n",
    )
    .expect("strong toml");

    let strong = mutate::mutate_project(&app, &Options::default()).expect("mutate strong quota");
    assert_eq!(strong.score.mutants, 1, "{:#?}", strong.mutants);
    assert_eq!(strong.score.killed, 1, "{:#?}", strong.mutants);
    assert_eq!(strong.score.score, Some(1.0));
    assert_eq!(strong.exit_code(), 0);
    assert_eq!(
        strong.mutants[0].covered_by,
        vec!["Quota: refinement/quota-spec"]
    );
    assert_eq!(strong.mutants[0].killed_by.len(), 1);
    assert_eq!(
        strong.mutants[0].killed_by[0].promise,
        "refinement/quota-spec"
    );
    assert_eq!(
        strong.mutants[0].killed_by[0].kind,
        Some(RefinementViolationKind::Invariant)
    );
    assert_eq!(
        strong.mutants[0].killed_by[0].property.as_deref(),
        Some("QuotaStrong!NonNegative")
    );

    // Weak spec: 0% score, exact same mutant SURVIVES.
    fs::write(
        app.join("anabasis.toml"),
        "[entry_points]\nmode = \"generic\"\n\n\
         [[refinements]]\n\
         name = \"quota-spec\"\n\
         spec = \"specs/QuotaWeak.tla\"\n\
         entity = \"Quota\"\n\
         fields = [\"remaining\"]\n\
         [refinements.mapping]\n\
         rem = \"IF committed = \\\"absent\\\" THEN 0 ELSE cvals.remaining\"\n",
    )
    .expect("weak toml");

    let weak = mutate::mutate_project(&app, &Options::default()).expect("mutate weak quota");
    assert_eq!(weak.score.mutants, 1, "{:#?}", weak.mutants);
    assert_eq!(weak.score.killed, 0, "{:#?}", weak.mutants);
    assert_eq!(weak.score.survived, 1, "{:#?}", weak.mutants);
    assert_eq!(weak.score.score, Some(0.0));
    assert_eq!(weak.exit_code(), 1);
    assert_eq!(
        weak.mutants[0].covered_by,
        vec!["Quota: refinement/quota-spec"]
    );
    assert!(weak.mutants[0].killed_by.is_empty());
}

#[test]
fn pre_existing_refinement_violation_never_falsely_kills_mutant() {
    let dir = TempDir::new("mutate-refine-preexisting");

    // 1. `refine-ledger/buggy` ALREADY violates `LedgerStrong!ClosedIsEmpty` in
    //    `closeAccount` (no `balance: 0` guard in `closeAccount`).
    let buggy_ledger = dir.0.join("buggy-ledger");
    copy_fixture("refine-ledger/buggy", &buggy_ledger);

    let orig_check = anabasis::check_project(&buggy_ledger, Checker::everystate(), None)
        .expect("check buggy ledger");
    assert_eq!(orig_check.refinements.len(), 1);
    assert_eq!(orig_check.refinements[0].verdict, Verdict::Violated);
    let orig_ref_finding = &orig_check.refinements[0].findings[0];

    // Harmless mutation in `openAccount` (changes the refinement slice without
    // introducing any new violation): pre-existing `closeAccount` violation
    // must NOT falsely kill it!
    let harmless = replace_mutant(
        &buggy_ledger,
        "src/ledger.ts",
        Operator::DropStatusGuard,
        "reorders create data fields harmlessly",
        "data: { status: AccountStatus.ACTIVE, balance: 0 },",
        "data: { balance: 0, status: AccountStatus.ACTIVE },",
    );
    // Mutant dropping `status: AccountStatus.ACTIVE` in `creditAccount`:
    // changes the model (built-in promises stay green because credit doesn't
    // write status, and refinement still hits the pre-existing violation or a
    // genuinely new one in `creditAccount`).
    let mut generated = mutate::generate(&buggy_ledger).expect("generate buggy ledger mutants");
    generated.push(harmless);

    let report =
        mutate::check_mutants(&buggy_ledger, &Options::default(), generated).expect("mutate buggy");
    assert!(
        report.original.findings >= 1,
        "original.findings must count pre-existing refinement findings: {:#?}",
        report.original
    );

    // Every killed mutant must NEVER cite the pre-existing finding!
    for o in &report.mutants {
        for kill in &o.killed_by {
            let is_preexisting = kill.promise == "refinement/ledger-balance"
                && kill.entity == "LedgerAccount"
                && kill.file.as_deref() == Some(orig_ref_finding.at.file.as_str())
                && kill.function == orig_ref_finding.function
                && kill.kind == Some(orig_ref_finding.kind)
                && kill.property.as_deref() == Some(orig_ref_finding.property.as_str());
            assert!(
                !is_preexisting,
                "mutant {} was falsely killed by pre-existing refinement violation: {kill:#?}",
                o.id
            );
        }
    }

    // 2. Also verify a mutant that changes an already-violated refinement
    //    without being killed by a clean promise gets `Status::Unknown` (never
    //    a false `Killed` from BFS reordering, and never a false `Survived`
    //    from masking behind the first counterexample).
    let survive_app = dir.0.join("buggy-unknown");
    copy_fixture("refine-ledger/buggy", &survive_app);
    let ledger_path = survive_app.join("src/ledger.ts");
    let src = fs::read_to_string(&ledger_path).expect("read ledger");
    let patched = src.replace(
        "  if (amount <= 0 || amount > 1) {\n    return;\n  }\n  return prisma.ledgerAccount.updateMany(",
        "  if (amount <= 0 || amount > 1) {\n    return;\n  }\n  const cur = await prisma.ledgerAccount.findUnique({ where: { id } });\n  if (!cur || cur.status !== AccountStatus.ACTIVE) {\n    return;\n  }\n  return prisma.ledgerAccount.updateMany(",
    );
    fs::write(&ledger_path, patched).expect("write patched ledger");

    let drop_precheck = mutate::mutate_project(
        &survive_app,
        &Options {
            operators: vec![Operator::DropStatusCheck],
            ..Options::default()
        },
    )
    .expect("mutate drop-status-check on buggy ledger");
    assert_eq!(
        drop_precheck.mutants.len(),
        1,
        "{:#?}",
        drop_precheck.mutants
    );
    assert_eq!(
        drop_precheck.mutants[0].status,
        Status::Unknown,
        "mutating an already-violated refinement without another kill must yield Unknown (never false Killed or false Survived): {:#?}",
        drop_precheck.mutants[0]
    );
    assert!(
        drop_precheck.mutants[0]
            .why
            .as_deref()
            .is_some_and(|w| w.contains("already violated on the original")),
        "{:#?}",
        drop_precheck.mutants[0]
    );
    assert!(drop_precheck.mutants[0].killed_by.is_empty());
    assert!(
        drop_precheck
            .notes
            .iter()
            .any(|n| n.contains("already failed refinement")),
        "{:#?}",
        drop_precheck.notes
    );

    // 2b. Two-bug BFS-depth reordering regression test (Round 1 soundness
    //     finding): original has TWO pre-existing violations of the same
    //     refinement (`closeA` shallower than `closeB`, which has a redundant
    //     `findUnique + if` pre-check). Dropping that harmless pre-check in
    //     `closeB` shortens `closeB`'s counterexample path so BFS hits `closeB`
    //     first — MUST NEVER falsely kill the harmless mutant!
    let bfs_app = dir.0.join("bfs-reorder");
    copy_fixture("refine-ledger/buggy", &bfs_app);
    let bfs_ledger = bfs_app.join("src/ledger.ts");
    let mut bfs_src = fs::read_to_string(&bfs_ledger).expect("read ledger");
    bfs_src.push_str(
        "\nexport async function closeAccountSecondary(prisma: PrismaClient, id: string) {\n\
           const cur = await prisma.ledgerAccount.findUnique({ where: { id } });\n\
           if (!cur || cur.status !== AccountStatus.ACTIVE) {\n\
             return;\n\
           }\n\
           return prisma.ledgerAccount.updateMany({\n\
             where: { id, status: AccountStatus.ACTIVE },\n\
             data: { status: AccountStatus.CLOSED },\n\
           });\n\
         }\n",
    );
    fs::write(&bfs_ledger, bfs_src).expect("write bfs ledger");
    let bfs_rep = mutate::mutate_project(
        &bfs_app,
        &Options {
            operators: vec![Operator::DropStatusCheck],
            ..Options::default()
        },
    )
    .expect("mutate bfs reorder");
    assert_eq!(bfs_rep.mutants.len(), 1, "{:#?}", bfs_rep.mutants);
    assert_eq!(
        bfs_rep.mutants[0].status,
        Status::Unknown,
        "harmless drop-status-check on already-violated 2-bug refinement must NEVER falsely kill: {:#?}",
        bfs_rep.mutants[0]
    );
    assert!(bfs_rep.mutants[0].killed_by.is_empty());

    // 2c. Clean sibling refinement STILL kills mutants even when another
    //     refinement on the same entity was already violated on the original.
    let two_refs_app = dir.0.join("two-refs");
    copy_fixture("refine-ledger/buggy", &two_refs_app);
    let two_toml_path = two_refs_app.join("anabasis.toml");
    let mut two_toml = fs::read_to_string(&two_toml_path).expect("read toml");
    two_toml.push_str(
        "\n[[refinements]]\n\
         name = \"ledger-non-negative\"\n\
         spec = \"specs/LedgerWeak.tla\"\n\
         entity = \"LedgerAccount\"\n\
         fields = [\"balance\"]\n\
         invariants = [\"TypeOK\", \"BalanceNonNegative\"]\n\
         [refinements.mapping]\n\
         state = \"committed\"\n\
         balance = \"IF committed = \\\"absent\\\" THEN 0 ELSE cvals.balance\"\n\
         [refinements.constants]\n\
         MAX_DELTA = \"1\"\n",
    );
    fs::write(&two_toml_path, two_toml).expect("write two-refs toml");
    let two_rep = mutate::mutate_project(
        &two_refs_app,
        &Options {
            operators: vec![Operator::RelaxConditionalUpdate],
            ..Options::default()
        },
    )
    .expect("mutate two-refs");
    assert_eq!(two_rep.mutants.len(), 1, "{:#?}", two_rep.mutants);
    assert_eq!(
        two_rep.mutants[0].status,
        Status::Killed,
        "clean sibling refinement `ledger-non-negative` must still kill debit mutant: {:#?}",
        two_rep.mutants[0]
    );
    assert!(
        two_rep.mutants[0]
            .killed_by
            .iter()
            .all(|k| k.promise == "refinement/ledger-non-negative"),
        "already-violated `ledger-balance` must never appear in killed_by: {:#?}",
        two_rep.mutants[0].killed_by
    );

    // 3. `refine-escrow/buggy` (pre-existing built-in + refinement violations):
    //    zero pre-existing false kills across all generated mutants.
    let buggy_escrow = dir.0.join("buggy-escrow");
    copy_fixture("refine-escrow/buggy", &buggy_escrow);
    let escrow_check = anabasis::check_project(&buggy_escrow, Checker::everystate(), None)
        .expect("check buggy escrow");
    let pre_ref_sigs: BTreeSet<(String, Option<String>, String, String)> = escrow_check
        .refinements
        .iter()
        .flat_map(|r| {
            r.findings.iter().map(move |f| {
                (
                    format!("refinement/{}", r.name),
                    f.function.clone(),
                    f.kind.to_string(),
                    f.property.clone(),
                )
            })
        })
        .collect();
    assert!(!pre_ref_sigs.is_empty());

    let escrow_mut =
        mutate::mutate_project(&buggy_escrow, &Options::default()).expect("mutate buggy escrow");
    assert!(escrow_mut.original.findings >= pre_ref_sigs.len());
    for o in &escrow_mut.mutants {
        for kill in &o.killed_by {
            if kill.promise.starts_with("refinement/") {
                let sig = (
                    kill.promise.clone(),
                    kill.function.clone(),
                    kill.kind.expect("kind").to_string(),
                    kill.property.clone().expect("property"),
                );
                assert!(
                    !pre_ref_sigs.contains(&sig),
                    "escrow mutant {} falsely killed by pre-existing refinement finding {sig:?}",
                    o.id
                );
            }
        }
    }
}

#[test]
fn new_havoc_and_opaque_refinement_findings_are_not_modeled_never_killed() {
    let dir = TempDir::new("mutate-refine-havoc");

    // 1. Mutant introducing a new `uncovered` / `havoc` entry (`$executeRawUnsafe`
    //    with dynamic SQL): even though the refinement fails on the mutated
    //    project, `anabasis mutate` MUST classify it as `NotModeled` before `Killed`.
    let app = dir.0.join("new-havoc");
    copy_fixture("refine-ledger/fixed", &app);

    let havoc_mutant = replace_mutant(
        &app,
        "src/ledger.ts",
        Operator::RelaxConditionalUpdate,
        "replaces guarded closeAccount with unmodeled dynamic SQL",
        "return prisma.ledgerAccount.updateMany({\n    where: { id, status: AccountStatus.ACTIVE, balance: 0 },\n    data: { status: AccountStatus.CLOSED },\n  });",
        "return prisma.$executeRawUnsafe(`UPDATE \"LedgerAccount\" SET status = 'CLOSED' WHERE id = '${id}'`);",
    );

    // Sanity check: applying that mutation really does make the refinement fail.
    let check_copy = dir.0.join("new-havoc-check");
    copy_fixture("refine-ledger/fixed", &check_copy);
    let orig_src = fs::read_to_string(check_copy.join("src/ledger.ts")).expect("src");
    fs::write(
        check_copy.join("src/ledger.ts"),
        havoc_mutant.apply(&orig_src),
    )
    .expect("write");
    let check_rep =
        anabasis::check_project(&check_copy, Checker::everystate(), None).expect("check");
    assert!(
        !check_rep.uncovered.is_empty(),
        "mutant must introduce an uncovered entry"
    );
    assert_eq!(
        check_rep.refinements[0].verdict,
        Verdict::Violated,
        "refinement must fail on the havoc mutant"
    );

    // Now run `anabasis mutate`: MUST be `NotModeled`, NEVER `Killed`!
    let report =
        mutate::check_mutants(&app, &Options::default(), vec![havoc_mutant]).expect("mutate");
    assert_eq!(report.mutants.len(), 1);
    let o = &report.mutants[0];
    assert_eq!(
        o.status,
        Status::NotModeled,
        "mutant introducing havoc must be NotModeled, never Killed by refinement: {o:#?}"
    );
    assert!(o.killed_by.is_empty());
    assert!(
        o.why
            .as_deref()
            .is_some_and(|w| w.contains("not covered by the extractor")),
        "{o:#?}"
    );
    // 2. Pre-existing `uncovered` write: a mutant whose ONLY new refinement
    //    finding sits at that pre-existing opaque site must get `NotModeled`,
    //    never `Killed`.
    let opaque_app = dir.0.join("preexisting-opaque");
    fs::create_dir_all(opaque_app.join("prisma")).expect("prisma");
    fs::create_dir_all(opaque_app.join("src")).expect("src");
    fs::create_dir_all(opaque_app.join("specs")).expect("specs");
    fs::write(
        opaque_app.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\
         model Bucket {\n  id String @id\n  units Int @default(1)\n}\n",
    )
    .expect("schema");
    fs::write(
        opaque_app.join("anabasis.toml"),
        "[entry_points]\nmode = \"generic\"\n\n\
         [[refinements]]\n\
         name = \"bucket-spec\"\n\
         spec = \"specs/BucketSpec.tla\"\n\
         entity = \"Bucket\"\n\
         fields = [\"units\"]\n\
         invariants = [\"NonNegative\"]\n\
         [refinements.mapping]\n\
         u = \"IF committed = \\\"absent\\\" THEN 0 ELSE cvals.units\"\n",
    )
    .expect("toml");
    fs::write(
        opaque_app.join("specs/BucketSpec.tla"),
        "---- MODULE BucketSpec ----\n\
         EXTENDS Integers\n\
         VARIABLE u\n\
         vars == <<u>>\n\
         NonNegative == u >= 0\n\
         Init == u = 0\n\
         Create == u = 0 /\\ u' = 1\n\
         Write == u >= 2 /\\ u' \\in Int\n\
         Next == Create \\/ Write\n\
         ====\n",
    )
    .expect("spec");
    // Original: `units` starts at 1, never reaches 2, so the guarded opaque
    // write (`where: { id, units: { gte: 2 } }`) never fires -> refinement holds!
    // Dropping `units: { gte: 2 }` lets the pre-existing opaque write fire on
    // `units = 1`, breaking `NonNegative` AT the pre-existing `uncovered` site!
    fs::write(
        opaque_app.join("src/bucket.ts"),
        "import { PrismaClient } from '@prisma/client';\n\
         declare function externalUnits(): number;\n\
         export async function createBucket(prisma: PrismaClient) {\n\
           return prisma.bucket.create({ data: { units: 1 } });\n\
         }\n\
         export async function adjustBucket(prisma: PrismaClient, id: string) {\n\
           return prisma.bucket.updateMany({\n\
             where: { id, units: { gte: 2 } },\n\
             data: { units: externalUnits() },\n\
           });\n\
         }\n",
    )
    .expect("bucket.ts");

    let opaque_orig =
        anabasis::check_project(&opaque_app, Checker::everystate(), None).expect("check orig");
    assert!(
        !opaque_orig.uncovered.is_empty(),
        "expected pre-existing uncovered entry for externalUnits(): {opaque_orig:#?}"
    );
    assert_eq!(
        opaque_orig.refinements[0].verdict,
        Verdict::Holds,
        "original must hold while guard keeps opaque write unreachable: {opaque_orig:#?}"
    );

    let opaque_mut = mutate::mutate_project(&opaque_app, &Options::default()).expect("mutate");
    assert_eq!(opaque_mut.mutants.len(), 1, "{:#?}", opaque_mut.mutants);
    assert_eq!(
        opaque_mut.mutants[0].status,
        Status::NotModeled,
        "new refinement finding sitting at pre-existing uncovered site must be NotModeled, never Killed: {:#?}",
        opaque_mut.mutants[0]
    );
    assert!(opaque_mut.mutants[0].killed_by.is_empty());

    // 3. In-transaction pre-existing opaque write committed on a later step
    //    (Round 1 soundness finding): Step 1 writes `externalUnits()` (in
    //    `uncovered`, leaving `cvals.units` untouched), and Step 2 performs a
    //    followed write (`increment: 1`) that commits the transaction (`cvals`
    //    becomes negative). `f.at` points to Step 2 (NOT in `uncovered`), so
    //    only scanning all steps in `f.trace` catches this -> `NotModeled`,
    //    never `Killed`.
    let tx_opaque_app = dir.0.join("tx-preexisting-opaque");
    fs::create_dir_all(tx_opaque_app.join("prisma")).expect("prisma");
    fs::create_dir_all(tx_opaque_app.join("src")).expect("src");
    fs::create_dir_all(tx_opaque_app.join("specs")).expect("specs");
    fs::copy(
        opaque_app.join("prisma/schema.prisma"),
        tx_opaque_app.join("prisma/schema.prisma"),
    )
    .expect("schema");
    fs::copy(
        opaque_app.join("anabasis.toml"),
        tx_opaque_app.join("anabasis.toml"),
    )
    .expect("toml");
    fs::copy(
        opaque_app.join("specs/BucketSpec.tla"),
        tx_opaque_app.join("specs/BucketSpec.tla"),
    )
    .expect("spec");
    fs::write(
        tx_opaque_app.join("src/bucket.ts"),
        "import { PrismaClient } from '@prisma/client';\n\
         declare function externalUnits(): number;\n\
         export async function createBucket(prisma: PrismaClient) {\n\
           return prisma.bucket.create({ data: { units: 1 } });\n\
         }\n\
         export async function adjustBucket(prisma: PrismaClient, id: string) {\n\
           return prisma.$transaction(async (tx) => {\n\
             await tx.bucket.updateMany({\n\
               where: { id, units: { gte: 2 } },\n\
               data: { units: externalUnits() },\n\
             });\n\
             await tx.bucket.updateMany({\n\
               where: { id },\n\
               data: { units: { increment: 0 } },\n\
             });\n\
           });\n\
         }\n",
    )
    .expect("tx bucket.ts");

    let tx_orig =
        anabasis::check_project(&tx_opaque_app, Checker::everystate(), None).expect("check tx");
    assert_eq!(tx_orig.refinements[0].verdict, Verdict::Holds);
    assert!(!tx_orig.uncovered.is_empty());

    let tx_mut = mutate::mutate_project(
        &tx_opaque_app,
        &Options {
            operators: vec![Operator::RelaxConditionalUpdate],
            ..Options::default()
        },
    )
    .expect("mutate tx opaque");
    assert_eq!(tx_mut.mutants.len(), 1, "{:#?}", tx_mut.mutants);
    assert_eq!(
        tx_mut.mutants[0].status,
        Status::NotModeled,
        "in-tx opaque write committed on a later step must be NotModeled, never Killed: {:#?}",
        tx_mut.mutants[0]
    );
    assert!(tx_mut.mutants[0].killed_by.is_empty());
}

#[test]
fn cli_entity_scoping_on_refinement_only_entity() {
    let dir = TempDir::new("mutate-refine-cli-entity");
    let app = dir.0.join("app");
    fs::create_dir_all(app.join("prisma")).expect("prisma");
    fs::create_dir_all(app.join("src")).expect("src");
    fs::create_dir_all(app.join("specs")).expect("specs");

    fs::write(
        app.join("prisma/schema.prisma"),
        "datasource db {\n  provider = \"postgresql\"\n}\n\
         model Quota {\n  id String @id\n  remaining Int @default(2)\n}\n\
         model Note {\n  id String @id\n  label String\n}\n",
    )
    .expect("schema");
    fs::write(
        app.join("anabasis.toml"),
        "[entry_points]\nmode = \"generic\"\n\n\
         [[refinements]]\n\
         name = \"quota-spec\"\n\
         spec = \"specs/QuotaStrong.tla\"\n\
         entity = \"Quota\"\n\
         fields = [\"remaining\"]\n\
         invariants = [\"NonNegative\"]\n\
         [refinements.mapping]\n\
         rem = \"IF committed = \\\"absent\\\" THEN 0 ELSE cvals.remaining\"\n",
    )
    .expect("toml");
    fs::write(
        app.join("specs/QuotaStrong.tla"),
        "---- MODULE QuotaStrong ----\n\
         EXTENDS Integers\n\
         VARIABLE rem\n\
         vars == <<rem>>\n\
         NonNegative == rem >= 0\n\
         Init == rem = 0\n\
         Create == rem = 0 /\\ rem' = 2\n\
         Consume == rem >= 1 /\\ rem' = rem - 1\n\
         Next == Create \\/ Consume\n\
         ====\n",
    )
    .expect("spec");
    fs::write(
        app.join("src/quota.ts"),
        "import { PrismaClient } from '@prisma/client';\n\
         export async function initQuota(prisma: PrismaClient) {\n\
           return prisma.quota.create({ data: { remaining: 2 } });\n\
         }\n\
         export async function consumeQuota(prisma: PrismaClient, id: string) {\n\
           return prisma.quota.updateMany({\n\
             where: { id, remaining: { gte: 1 } },\n\
             data: { remaining: { decrement: 1 } },\n\
           });\n\
         }\n\
         export async function renameNote(prisma: PrismaClient, id: string) {\n\
           return prisma.note.updateMany({\n\
             where: { id, label: 'old' },\n\
             data: { label: 'new' },\n\
           });\n\
         }\n",
    )
    .expect("quota.ts");

    let out = Command::new(BIN)
        .args(["mutate", "--format", "json", "--entity", "Quota"])
        .arg(&app)
        .output()
        .expect("run cli");
    // 1 killed (Quota) + 1 not_covered (Note, which has no model at all) -> exit 1!
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(json["mutate"], mutate::VERSION);
    assert_eq!(json["score"]["killed"], 1);
    assert_eq!(json["score"]["not_covered"], 1);
    assert_eq!(json["score"]["unknown"], 0);
}

#[test]
fn misconfigured_refinement_fails_closed_with_exit_2_and_baseline_refusal_holds() {
    let dir = TempDir::new("mutate-refine-fail-closed");

    // 1. Missing `.tla` spec file.
    let missing_spec = dir.0.join("missing-spec");
    copy_fixture("refine-ledger/fixed", &missing_spec);
    let toml_path = missing_spec.join("anabasis.toml");
    let bad_toml = fs::read_to_string(&toml_path)
        .expect("toml")
        .replace("specs/LedgerStrong.tla", "specs/DoesNotExist.tla");
    fs::write(&toml_path, bad_toml).expect("write");
    let out = Command::new(BIN)
        .args(["mutate"])
        .arg(&missing_spec)
        .output()
        .expect("run");
    assert_eq!(
        out.status.code(),
        Some(2),
        "missing spec must exit 2, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Syntax error in `.tla` file.
    let syntax_err = dir.0.join("syntax-err");
    copy_fixture("refine-ledger/fixed", &syntax_err);
    fs::write(
        syntax_err.join("specs/LedgerStrong.tla"),
        "---- MODULE LedgerStrong ----\nBROKEN ===\n====\n",
    )
    .expect("write broken tla");
    let out = Command::new(BIN)
        .args(["mutate"])
        .arg(&syntax_err)
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(2));

    // 3. Incomplete variable mapping (missing `balance`).
    let missing_var = dir.0.join("missing-var");
    copy_fixture("refine-ledger/fixed", &missing_var);
    let toml_path = missing_var.join("anabasis.toml");
    let bad_toml = fs::read_to_string(&toml_path).expect("toml").replace(
        "balance = \"IF committed = \\\"absent\\\" THEN 0 ELSE cvals.balance\"",
        "",
    );
    fs::write(&toml_path, bad_toml).expect("write");
    let out = Command::new(BIN)
        .args(["mutate"])
        .arg(&missing_var)
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(2));

    // 4. Refused TLA+ operator (`TLCGet`).
    let refused_op = dir.0.join("refused-op");
    copy_fixture("refine-ledger/fixed", &refused_op);
    let spec_path = refused_op.join("specs/LedgerStrong.tla");
    let bad_spec = fs::read_to_string(&spec_path)
        .expect("spec")
        .replace("EXTENDS Integers", "EXTENDS Integers, TLC")
        .replace("balance >= 0", "balance >= 0 /\\ TLCGet(\"level\") >= 0");
    fs::write(&spec_path, bad_spec).expect("write");
    let out = Command::new(BIN)
        .args(["mutate"])
        .arg(&refused_op)
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(2));

    // 5. `anabasis.baseline.toml` STILL refuses `promise = "refinement/..."`
    //    fail-closed (exit 2 on `anabasis check`).
    let bad_baseline = dir.0.join("bad-baseline");
    copy_fixture("refine-ledger/buggy", &bad_baseline);
    fs::write(
        bad_baseline.join("anabasis.baseline.toml"),
        "baseline = 1\n\n[[finding]]\npromise = \"refinement/ledger-balance\"\nentity = \"LedgerAccount\"\nfile = \"src/ledger.ts\"\nfunction = \"closeAccount\"\n",
    )
    .expect("write baseline");
    let out = Command::new(BIN)
        .args(["check"])
        .arg(&bad_baseline)
        .output()
        .expect("run check");
    assert_eq!(
        out.status.code(),
        Some(2),
        "baseline with refinement/... must fail closed with exit 2: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
