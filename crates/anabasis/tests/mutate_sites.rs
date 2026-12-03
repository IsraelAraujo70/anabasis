//! Acceptance tests for mutation site discovery (`anabasis::mutate::generate`):
//! corpus twins with matching text, parse & layout invariants across every
//! fixed twin, exact mutant lists for selected twins, and every rule edge on a
//! dedicated fixture.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anabasis::ir::Loc;
use anabasis::mutate::{Edit, Mutant, Operator, generate};
use anabasis_corpus::{Variant, cases_dir, load};
use common::{case_twin, normalize_source};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mutate-sites")
}

/// Parses `source` with oxc and asserts there are no diagnostics.
fn assert_parses(source: &str, path: &Path, label: &str) {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "{label}: mutated file did not parse:\n{:?}\n--- source ---\n{source}",
        parsed.diagnostics
    );
}

/// Byte offsets of every `\n` and `\r` in `source`.
fn line_breaks(source: &str) -> Vec<(usize, u8)> {
    source
        .bytes()
        .enumerate()
        .filter(|&(_, b)| b == b'\n' || b == b'\r')
        .collect()
}

/// Applies non-overlapping edits from several mutants on the same file.
fn apply_combined(source: &str, mutants: &[&Mutant]) -> String {
    let mut edits: Vec<Edit> = mutants.iter().flat_map(|m| m.edits.clone()).collect();
    edits.sort_by_key(|e| (e.start, e.end));
    for pair in edits.windows(2) {
        assert!(
            pair[0].end <= pair[1].start,
            "overlapping edits: {:?} and {:?}",
            pair[0],
            pair[1]
        );
    }
    let combined = Mutant {
        operator: mutants[0].operator,
        at: mutants[0].at.clone(),
        what: String::new(),
        edits,
    };
    combined.apply(source)
}

/// Asserts that among the mutants generated for `case/fixed`, exactly one
/// mutant of `operator` turns `rel_file` into the buggy twin's `rel_file`
/// (up to comments and whitespace).
fn assert_single_twin_match(case: &str, rel_file: &str, operator: Operator) {
    let fixed_dir = case_twin(case, "fixed");
    let buggy_dir = case_twin(case, "buggy");
    let fixed_path = fixed_dir.join(rel_file);
    let buggy_path = buggy_dir.join(rel_file);
    let fixed_src = fs::read_to_string(&fixed_path).expect("read fixed file");
    let buggy_src = fs::read_to_string(&buggy_path).expect("read buggy file");
    let want = normalize_source(&buggy_src, &buggy_path);

    let mutants = generate(&fixed_dir).unwrap_or_else(|e| panic!("{case}: {e:?}"));
    let matches: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == operator && m.at.file == rel_file)
        .filter(|m| {
            let mutated = m.apply(&fixed_src);
            normalize_source(&mutated, &fixed_path) == want
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "{case}: expected exactly 1 {} mutant matching buggy twin, got {}.\nAll mutants on {rel_file}:\n{:#?}",
        operator.name(),
        matches.len(),
        mutants
            .iter()
            .filter(|m| m.at.file == rel_file)
            .collect::<Vec<_>>()
    );
}

/// Asserts that the two `drop-row-lock` mutants in `rel_file` (`ship` and
/// `cancel`), applied together, match the buggy twin's `rel_file`.
fn assert_double_lock_twin_match(case: &str, rel_file: &str) {
    let fixed_dir = case_twin(case, "fixed");
    let buggy_dir = case_twin(case, "buggy");
    let fixed_path = fixed_dir.join(rel_file);
    let buggy_path = buggy_dir.join(rel_file);
    let fixed_src = fs::read_to_string(&fixed_path).expect("read fixed file");
    let buggy_src = fs::read_to_string(&buggy_path).expect("read buggy file");
    let want = normalize_source(&buggy_src, &buggy_path);

    let mutants = generate(&fixed_dir).unwrap_or_else(|e| panic!("{case}: {e:?}"));
    let locks: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::DropRowLock && m.at.file == rel_file)
        .collect();
    assert_eq!(
        locks.len(),
        2,
        "{case}: expected 2 drop-row-lock mutants in {rel_file}, got {locks:#?}"
    );
    let mutated = apply_combined(&fixed_src, &locks);
    assert_eq!(
        normalize_source(&mutated, &fixed_path),
        want,
        "{case}: applying both drop-row-lock mutants did not match buggy twin"
    );
}

/// Checks parse, layout preservation (for ops 1..3), ordering, and uniqueness
/// for every mutant of `dir`.
fn assert_project_invariants(dir: &Path, label: &str) {
    let mutants = generate(dir).unwrap_or_else(|e| panic!("{label}: {e:?}"));
    let mut seen_files: Vec<String> = Vec::new();
    let mut prev: Option<(usize, u32, u32, Operator)> = None;
    let mut unique: BTreeSet<(String, Vec<Edit>)> = BTreeSet::new();

    for mutant in &mutants {
        let path = dir.join(&mutant.at.file);
        let original =
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mutated = mutant.apply(&original);
        let id = mutant.id();

        assert_parses(&mutated, &path, &format!("{label} {id}"));

        if matches!(
            mutant.operator,
            Operator::DropStatusGuard
                | Operator::RelaxConditionalUpdate
                | Operator::DropRowLock
                | Operator::DropStatusCheck
                | Operator::DropCountCheck
                | Operator::DropIdempotencyMarker
        ) {
            assert_eq!(
                mutated.len(),
                original.len(),
                "{label} {id}: byte length changed"
            );
            assert_eq!(
                line_breaks(&mutated),
                line_breaks(&original),
                "{label} {id}: line breaks moved"
            );
        }

        let file_idx = match seen_files.iter().position(|f| f == &mutant.at.file) {
            Some(i) => i,
            None => {
                seen_files.push(mutant.at.file.clone());
                seen_files.len() - 1
            }
        };
        let key = (file_idx, mutant.at.line, mutant.at.column, mutant.operator);
        if let Some(p) = prev {
            assert!(
                p <= key,
                "{label}: out of order: previous {p:?} > current {key:?} ({id})"
            );
        }
        prev = Some(key);

        assert!(
            unique.insert((mutant.at.file.clone(), mutant.edits.clone())),
            "{label}: duplicate mutant edits for {id}"
        );
    }
}

/// Returns the 1-based line range `[start, end]` of `export async function <name>`
/// in `tests/fixtures/mutate-sites/<rel_file>`.
fn fn_line_range(rel_file: &str, name: &str) -> (u32, u32) {
    let path = fixture_dir().join(rel_file);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let needle = format!("export async function {name}(");
    let mut start = None;
    for (i, line) in text.lines().enumerate() {
        let line_no = u32::try_from(i + 1).expect("line fits u32");
        if let Some(s) = start {
            if line == "}" {
                return (s, line_no);
            }
        } else if line.starts_with(&needle) {
            start = Some(line_no);
        }
    }
    panic!("function `{name}` not found in {rel_file}");
}

fn fixture_mutants_in(rel_file: &str, fn_name: &str) -> (String, Vec<Mutant>) {
    let dir = fixture_dir();
    let all = generate(&dir).expect("generate on fixture");
    let (start, end) = fn_line_range(rel_file, fn_name);
    let source = fs::read_to_string(dir.join(rel_file)).expect("read fixture file");
    let subset = all
        .into_iter()
        .filter(|m| m.at.file == rel_file && start <= m.at.line && m.at.line <= end)
        .collect();
    (source, subset)
}

fn loc(file: &str, line: u32, column: u32) -> Loc {
    Loc {
        file: file.into(),
        line,
        column,
    }
}

// ----- Corpus twins with the same text --------------------------------------

#[test]
fn twin_drop_status_guard_matches_buggy_text() {
    assert_single_twin_match(
        "20-order-cas-webhook",
        "src/orders/orders.service.ts",
        Operator::DropStatusGuard,
    );
    assert_single_twin_match(
        "124-payment-logged-cas",
        "src/payments/payments.service.ts",
        Operator::DropStatusGuard,
    );
}

#[test]
fn twin_relax_conditional_update_matches_buggy_text() {
    assert_single_twin_match(
        "33-job-queue-paused",
        "src/jobs/jobs.service.ts",
        Operator::RelaxConditionalUpdate,
    );
    assert_single_twin_match(
        "34-job-claim-parent-filter",
        "src/jobs/jobs.service.ts",
        Operator::RelaxConditionalUpdate,
    );
}

#[test]
fn twin_drop_row_lock_matches_buggy_text() {
    assert_single_twin_match(
        "31-transfer-lock-parent",
        "src/transfers/transfers.service.ts",
        Operator::DropRowLock,
    );
}

#[test]
fn twin_double_drop_row_lock_matches_buggy_text() {
    assert_double_lock_twin_match("02-order-ship-cancel", "src/orders/orders.service.ts");
    assert_double_lock_twin_match("22-order-uuidv7", "src/orders/orders.service.ts");
}

#[test]
fn twin_widen_status_list_matches_buggy_text() {
    assert_single_twin_match(
        "38-job-paid-call",
        "src/jobs/geocode.processor.ts",
        Operator::WidenStatusList,
    );
}

#[test]
fn twin_move_write_after_commit_matches_buggy_text() {
    assert_single_twin_match(
        "98-payment-client-subclass-tx",
        "src/payments/payments.service.ts",
        Operator::MoveWriteAfterCommit,
    );
}

#[test]
fn twin_change_lock_key_reproduces_03_account_lock_keys() {
    let fixed_dir = case_twin("03-account-lock-keys", "fixed");
    let rel = "src/risk/risk-decisions.consumer.ts";
    let fixed_src = fs::read_to_string(fixed_dir.join(rel)).expect("read fixed consumer");
    let mutants = generate(&fixed_dir).expect("generate");
    let hits: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::ChangeLockKey && m.at.file == rel)
        .collect();
    assert_eq!(hits.len(), 1, "{hits:#?}");
    let mutated = hits[0].apply(&fixed_src);
    assert!(
        mutated.contains(
            "await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${decision.accountId}))`;"
        ),
        "expected unprefixed advisory lock matching buggy twin:\n{mutated}"
    );
}

#[test]
fn twin_unwrap_configured_and_ambient_wrappers_generates_sites() {
    let m02 = generate(&case_twin("02-order-ship-cancel", "fixed")).expect("02");
    let u02: Vec<&Mutant> = m02
        .iter()
        .filter(|m| {
            m.operator == Operator::UnwrapTransaction && m.at.file == "src/orders/orders.service.ts"
        })
        .collect();
    assert_eq!(
        u02.len(),
        2,
        "expected ship and cancel runTransaction sites: {u02:#?}"
    );

    let m25 = generate(&case_twin("25-order-ambient-tx", "fixed")).expect("25");
    let u25: Vec<&Mutant> = m25
        .iter()
        .filter(|m| {
            m.operator == Operator::UnwrapTransaction && m.at.file == "src/orders/orders.service.ts"
        })
        .collect();
    assert_eq!(u25.len(), 1, "expected runInTx ambient site: {u25:#?}");
}

// ----- Every mutant parses and keeps layout ---------------------------------

#[test]
fn every_mutant_of_every_corpus_fixed_twin_parses_and_preserves_layout() {
    let projects = load(&cases_dir()).unwrap_or_else(|e| panic!("{e}"));
    let mut fixed_count = 0;
    for project in projects {
        if project.variant != Variant::Fixed {
            continue;
        }
        fixed_count += 1;
        assert_project_invariants(&project.dir, &project.id());
    }
    assert!(fixed_count > 0, "corpus has fixed twins");
}

#[test]
fn every_mutant_of_fixture_parses_and_preserves_layout() {
    assert_project_invariants(&fixture_dir(), "fixtures/mutate-sites");
}

// ----- Exact mutant lists for chosen corpus twins ---------------------------

#[test]
fn exact_mutants_of_20_order_cas_webhook() {
    let mutants = generate(&case_twin("20-order-cas-webhook", "fixed")).expect("generate");
    let got: Vec<(Operator, Loc, String)> = mutants
        .into_iter()
        .map(|m| (m.operator, m.at, m.what))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                Operator::DropStatusCheck,
                loc("src/orders/orders.service.ts", 20, 5),
                "removes status check `if (!ORDER_PREDECESSORS[to].includes(current.status))`"
                    .into(),
            ),
            (
                Operator::DropStatusGuard,
                loc("src/orders/orders.service.ts", 24, 20),
                "removes `status: current.status` from the `where` of order.updateMany".into(),
            ),
        ]
    );
}

#[test]
fn exact_mutants_of_31_transfer_lock_parent() {
    let mutants = generate(&case_twin("31-transfer-lock-parent", "fixed")).expect("generate");
    let got: Vec<(Operator, Loc, String)> = mutants
        .into_iter()
        .map(|m| (m.operator, m.at, m.what))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                Operator::UnwrapTransaction,
                loc("src/transfers/transfers.service.ts", 20, 12),
                "runs the callback of this.prisma.$transaction on the plain client".into(),
            ),
            (
                Operator::DropRowLock,
                loc("src/transfers/transfers.service.ts", 23, 7),
                "removes the lock `SELECT id FROM \"Transfer\" WHERE id = ${transferId} FOR UPDATE`"
                    .into(),
            ),
        ]
    );
}

#[test]
fn exact_mutants_of_33_job_queue_paused() {
    let mutants = generate(&case_twin("33-job-queue-paused", "fixed")).expect("generate");
    let got: Vec<(Operator, Loc, String)> = mutants
        .into_iter()
        .map(|m| (m.operator, m.at, m.what))
        .collect();
    let f = "src/jobs/jobs.service.ts";
    assert_eq!(
        got,
        vec![
            (
                Operator::DropStatusGuard,
                loc(f, 21, 29),
                "removes `status: QueueStatus.ACTIVE` from the `where` of queue.updateMany".into(),
            ),
            (
                Operator::RelaxConditionalUpdate,
                loc(f, 21, 57),
                "removes `running: 0` from the `where` of queue.updateMany".into(),
            ),
            (
                Operator::DropStatusGuard,
                loc(f, 32, 29),
                "removes `status: QueueStatus.PAUSED` from the `where` of queue.updateMany".into(),
            ),
            (
                Operator::UnwrapTransaction,
                loc(f, 43, 12),
                "runs the callback of this.prisma.$transaction on the plain client".into(),
            ),
            (
                Operator::RelaxConditionalUpdate,
                loc(f, 47, 29),
                "removes `queueId` from the `where` of job.updateMany".into(),
            ),
            (
                Operator::DropStatusGuard,
                loc(f, 47, 38),
                "removes `status: JobStatus.PENDING` from the `where` of job.updateMany".into(),
            ),
            (
                Operator::RelaxConditionalUpdate,
                loc(f, 47, 65),
                "removes `queue: { status: QueueStatus.ACTIVE }` from the `where` of job.updateMany"
                    .into(),
            ),
            (
                Operator::DropCountCheck,
                loc(f, 50, 7),
                "removes count check `if (claimed.count === 0)`".into(),
            ),
            (
                Operator::UnwrapTransaction,
                loc(f, 58, 12),
                "runs the callback of this.prisma.$transaction on the plain client".into(),
            ),
            (
                Operator::RelaxConditionalUpdate,
                loc(f, 60, 29),
                "removes `queueId` from the `where` of job.updateMany".into(),
            ),
            (
                Operator::DropStatusGuard,
                loc(f, 60, 38),
                "removes `status: JobStatus.RUNNING` from the `where` of job.updateMany".into(),
            ),
            (
                Operator::DropCountCheck,
                loc(f, 63, 7),
                "removes count check `if (finished.count === 0)`".into(),
            ),
            (
                Operator::RelaxConditionalUpdate,
                loc(f, 68, 31),
                "removes `running: { gt: 0 }` from the `where` of queue.updateMany".into(),
            ),
        ]
    );
}

// ----- Fixture tests: one per rule ------------------------------------------

#[test]
fn fixture_first_property_removes_comma_after() {
    let (src, mutants) = fixture_mutants_in("src/writes.ts", "firstProperty");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::DropStatusGuard);
    assert_eq!(
        mutants[0].what,
        "removes `status: 'PAID'` from the `where` of order.updateMany"
    );
    let mutated = mutants[0].apply(&src);
    assert!(
        mutated.contains("where: {                 id }"),
        "expected comma after first property to be blanked:\n{mutated}"
    );
}

#[test]
fn fixture_last_property_removes_comma_before() {
    let (src, mutants) = fixture_mutants_in("src/writes.ts", "lastProperty");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::DropStatusGuard);
    let mutated = mutants[0].apply(&src);
    assert!(
        mutated.contains("where: { id                 }"),
        "expected comma before last property to be blanked:\n{mutated}"
    );
}

#[test]
fn fixture_shorthand_properties_are_sites() {
    let (src, mutants) = fixture_mutants_in("src/writes.ts", "shorthandProperty");
    let summary: Vec<(Operator, &str)> = mutants
        .iter()
        .map(|m| (m.operator, m.what.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                Operator::DropStatusGuard,
                "removes `status` from the `where` of order.updateMany"
            ),
            (
                Operator::RelaxConditionalUpdate,
                "removes `amount` from the `where` of order.updateMany"
            ),
        ]
    );
    assert!(
        mutants[0]
            .apply(&src)
            .contains("where: { id        , amount }")
    );
    assert!(
        mutants[1]
            .apply(&src)
            .contains("where: { id, status         }")
    );
}

#[test]
fn fixture_multi_line_where_preserves_breaks_and_unicode_length() {
    let (src, mutants) = fixture_mutants_in("src/writes.ts", "multiLineWhere");
    assert_eq!(mutants.len(), 3, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::DropStatusGuard);
    assert_eq!(
        mutants[0].what,
        "removes `status: { in: ['PENDING', 'PAID'], }` from the `where` of order.updateMany"
    );
    assert_eq!(mutants[1].operator, Operator::WidenStatusList);
    assert_eq!(
        mutants[1].what,
        "adds `'SHIPPED'` to `status.in` of order.updateMany"
    );
    assert_eq!(mutants[2].operator, Operator::RelaxConditionalUpdate);
    assert_eq!(
        mutants[2].what,
        "removes `note: 'café — résumé'` from the `where` of order.updateMany"
    );

    for m in [&mutants[0], &mutants[2]] {
        let mutated = m.apply(&src);
        assert_eq!(mutated.len(), src.len());
        assert_eq!(line_breaks(&mutated), line_breaks(&src));
        assert_parses(&mutated, &fixture_dir().join("src/writes.ts"), &m.id());
    }
    assert_parses(
        &mutants[1].apply(&src),
        &fixture_dir().join("src/writes.ts"),
        &mutants[1].id(),
    );
    // The comment on the `id,` line stays intact while its comma is blanked.
    assert!(mutants[0].apply(&src).contains("id  // keep the row key"));
}

#[test]
fn fixture_compound_model_name_matches_lower_camel_case() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "compoundModelName");
    let summary: Vec<(Operator, &str)> = mutants
        .iter()
        .map(|m| (m.operator, m.what.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                Operator::DropStatusGuard,
                "removes `status: 'PENDING'` from the `where` of orderLine.updateMany"
            ),
            (
                Operator::RelaxConditionalUpdate,
                "removes `quantity: { gt: 0 }` from the `where` of orderLine.updateMany"
            ),
        ]
    );
}

#[test]
fn fixture_update_keeps_unique_field() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "updateKeepsUnique");
    let summary: Vec<(Operator, &str)> = mutants
        .iter()
        .map(|m| (m.operator, m.what.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                Operator::DropStatusGuard,
                "removes `status: 'PENDING'` from the `where` of order.update"
            ),
            (
                Operator::RelaxConditionalUpdate,
                "removes `amount: 10` from the `where` of order.update"
            ),
        ]
    );
}

#[test]
fn fixture_where_variable_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "whereVariable");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_where_with_spread_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "whereWithSpread");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_where_logical_and_unknown_fields_are_never_removed() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "whereLogicalAndUnknownFields");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_where_non_identifier_keys_are_not_sites() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "whereNonIdentifierKeys");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_update_without_unique_field_left_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "updateWithoutUniqueLeft");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_status_as_only_property_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "statusOnlyProperty");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_unknown_model_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "unknownModel");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_unique_fields_are_never_relaxed() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "uniqueFieldsNeverRelaxed");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_missing_data_property_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "missingDataProperty");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_long_quote_is_truncated() {
    let (_, mutants) = fixture_mutants_in("src/writes.ts", "longQuoteIsTruncated");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert!(
        mutants[0].what.contains("...`"),
        "expected long quote to be truncated: {}",
        mutants[0].what
    );
}

#[test]
fn fixture_drop_for_update_lock() {
    let (src, mutants) = fixture_mutants_in("src/locks.ts", "dropForUpdateLock");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::DropRowLock);
    assert_eq!(
        mutants[0].what,
        "removes the lock `SELECT id FROM \"Order\" WHERE id = ${id} FOR UPDATE`"
    );
    let mutated = mutants[0].apply(&src);
    assert_eq!(mutated.len(), src.len());
    assert_eq!(line_breaks(&mutated), line_breaks(&src));
    assert_parses(&mutated, &fixture_dir().join("src/locks.ts"), "for-update");
}

#[test]
fn fixture_drop_advisory_lock() {
    let (src, mutants) = fixture_mutants_in("src/locks.ts", "dropAdvisoryLock");
    assert_eq!(mutants.len(), 2, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::DropRowLock);
    assert_eq!(
        mutants[0].what,
        "removes the lock `SELECT pg_advisory_xact_lock(hashtext(${id}))`"
    );
    let mutated = mutants[0].apply(&src);
    assert_eq!(mutated.len(), src.len());
    assert_eq!(line_breaks(&mutated), line_breaks(&src));

    assert_eq!(mutants[1].operator, Operator::ChangeLockKey);
    assert!(
        mutants[1]
            .apply(&src)
            .contains("SELECT pg_advisory_xact_lock(hashtext(${`mutated:${id}`}))"),
        "{}",
        mutants[1].apply(&src)
    );
}

#[test]
fn fixture_drop_multi_line_unicode_lock() {
    let (src, mutants) = fixture_mutants_in("src/locks.ts", "dropMultiLineUnicodeLock");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::DropRowLock);
    let mutated = mutants[0].apply(&src);
    assert_eq!(mutated.len(), src.len());
    assert_eq!(line_breaks(&mutated), line_breaks(&src));
    assert_parses(
        &mutated,
        &fixture_dir().join("src/locks.ts"),
        "unicode-lock",
    );
}

#[test]
fn fixture_lock_whose_result_is_used_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/locks.ts", "lockResultUsed");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_lock_not_whole_statement_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/locks.ts", "lockNotWholeStatement");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_non_lock_raw_sql_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/locks.ts", "nonLockRawSql");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_lock_inside_a_statement_that_writes_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/locks.ts", "lockInsideAWrite");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_unwrap_after_a_line_with_no_semicolon_is_not_a_site() {
    // `findUnique({...})` then `(async ...)(prisma)` would be one call.
    let (_, mutants) = fixture_mutants_in("src/nosemi.ts", "unwrapAfterALineWithNoSemicolon");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_unwrap_after_a_property_named_like_a_keyword_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/nosemi.ts", "unwrapAfterAPropertyNamedLikeAKeyword");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_unwrap_after_await_is_a_site_without_semicolons() {
    let (src, mutants) = fixture_mutants_in("src/nosemi.ts", "unwrapAfterAwaitWithNoSemicolon");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::UnwrapTransaction);
    let mutated = mutants[0].apply(&src);
    let one_line = mutated.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        one_line.contains("await (async (tx: TransactionClient) => {"),
        "{mutated}"
    );
}

#[test]
fn fixture_lock_that_keeps_its_neighbours_apart_is_not_a_site() {
    // Without the lock's `;`, `findUnique` then `(globalThis ...)` is a call.
    let (_, mutants) = fixture_mutants_in(
        "src/nosemi.ts",
        "lockBetweenALineWithNoSemicolonAndAParenthesis",
    );
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_lock_between_lines_with_no_semicolon_is_a_site() {
    let (_, mutants) = fixture_mutants_in("src/nosemi.ts", "lockBetweenLinesWithNoSemicolon");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::DropRowLock);
}

#[test]
fn fixture_unwrap_arrow_transaction() {
    let (src, mutants) = fixture_mutants_in("src/transactions.ts", "unwrapArrowTransaction");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::UnwrapTransaction);
    assert_eq!(
        mutants[0].what,
        "runs the callback of prisma.$transaction on the plain client"
    );
    let mutated = mutants[0].apply(&src);
    assert!(
        mutated.contains("return                    (async (tx: TransactionClient) => {"),
        "expected blanked callee keeping `(`:\n{mutated}"
    );
    assert!(
        mutated.contains("  })(prisma);"),
        "expected `)(prisma)` at call close:\n{mutated}"
    );
    assert_parses(
        &mutated,
        &fixture_dir().join("src/transactions.ts"),
        "unwrap-arrow",
    );
}

#[test]
fn fixture_unwrap_function_with_options() {
    let (src, mutants) = fixture_mutants_in("src/transactions.ts", "unwrapFunctionWithOptions");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::UnwrapTransaction);
    let mutated = mutants[0].apply(&src);
    assert!(
        !mutated.contains("isolationLevel"),
        "expected options to be removed:\n{mutated}"
    );
    assert!(
        mutated.contains(")(prisma);"),
        "expected `)(prisma)` at call close:\n{mutated}"
    );
    assert_parses(
        &mutated,
        &fixture_dir().join("src/transactions.ts"),
        "unwrap-function-options",
    );
}

#[test]
fn fixture_unwrap_zero_param_callback() {
    let (src, mutants) = fixture_mutants_in("src/transactions.ts", "unwrapZeroParamCallback");
    assert_eq!(mutants.len(), 1, "{mutants:#?}");
    assert_eq!(mutants[0].operator, Operator::UnwrapTransaction);
    let mutated = mutants[0].apply(&src);
    assert!(
        mutated.contains("return                    (async () => 1)(prisma);"),
        "{mutated}"
    );
}

#[test]
fn fixture_multi_line_callee_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/transactions.ts", "multiLineCallee");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_array_form_transaction_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/transactions.ts", "arrayFormTransaction");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_variable_callback_transaction_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/transactions.ts", "variableCallbackTransaction");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_two_param_callback_transaction_is_not_a_site() {
    let (_, mutants) = fixture_mutants_in("src/transactions.ts", "twoParamCallbackTransaction");
    assert!(mutants.is_empty(), "{mutants:#?}");
}

#[test]
fn fixture_new_operators_cover_positive_and_negative_edges() {
    // drop-status-check: direct, 1-hop predicate, `||` arm preserving `!order`,
    // and negative cases (HTTP numeric status, write-returning branch).
    let (gsrc, m) = fixture_mutants_in("src/guards.ts", "dropDirectStatusCheck");
    assert_eq!(m.len(), 1, "{m:#?}");
    assert_eq!(m[0].operator, Operator::DropStatusCheck);
    assert!(!m[0].apply(&gsrc).contains("if (order.status !== 'PAID')"));

    let (gsrc, m) = fixture_mutants_in("src/guards.ts", "dropPredicateStatusCheck");
    assert_eq!(m.len(), 1, "{m:#?}");
    assert_eq!(m[0].operator, Operator::DropStatusCheck);
    assert!(!m[0].apply(&gsrc).contains("if (!isPaidOrder(order))"));

    let (gsrc, m) = fixture_mutants_in("src/guards.ts", "dropOrArmStatusCheck");
    assert_eq!(m.len(), 1, "{m:#?}");
    assert_eq!(m[0].operator, Operator::DropStatusCheck);
    let or_mut = m[0].apply(&gsrc);
    assert!(
        or_mut.contains("if (!order"),
        "must keep null guard:\n{or_mut}"
    );
    assert!(
        !or_mut.contains("if (!order || order.status"),
        "must remove status arm:\n{or_mut}"
    );

    let (_, m) = fixture_mutants_in("src/guards.ts", "httpStatusCheckNotASite");
    assert!(m.is_empty(), "{m:#?}");
    let (_, m) = fixture_mutants_in("src/guards.ts", "statusCheckReturningWriteNotASite");
    assert!(m.is_empty(), "{m:#?}");

    // drop-count-check: zero with guarded work, positive block, and trailing no-op skipped.
    let (gsrc, m) = fixture_mutants_in("src/guards.ts", "dropCountCheckZeroWithWork");
    let count_m: Vec<&Mutant> = m
        .iter()
        .filter(|x| x.operator == Operator::DropCountCheck)
        .collect();
    assert_eq!(count_m.len(), 1, "{m:#?}");
    assert!(
        !count_m[0]
            .apply(&gsrc)
            .contains("if (moved.count === 0) return;")
    );

    let (gsrc, m) = fixture_mutants_in("src/guards.ts", "dropCountCheckPositiveBlock");
    let count_m: Vec<&Mutant> = m
        .iter()
        .filter(|x| x.operator == Operator::DropCountCheck)
        .collect();
    assert_eq!(count_m.len(), 1, "{m:#?}");
    assert!(!count_m[0].apply(&gsrc).contains("if (moved.count === 1)"));

    let (_, m) = fixture_mutants_in("src/guards.ts", "trailingCountCheckNotASite");
    assert!(
        m.iter().all(|x| x.operator != Operator::DropCountCheck),
        "trailing count check before read-only return must not emit drop-count-check: {m:#?}"
    );

    // drop-idempotency-marker: sole-use pair vs binding used later.
    let (gsrc, m) = fixture_mutants_in("src/guards.ts", "dropIdempotencyMarkerPair");
    let idem: Vec<&Mutant> = m
        .iter()
        .filter(|x| x.operator == Operator::DropIdempotencyMarker)
        .collect();
    assert_eq!(idem.len(), 1, "{m:#?}");
    let idem_mut = idem[0].apply(&gsrc);
    assert_eq!(idem_mut.matches("processedEvent.createMany").count(), 1);
    assert!(!idem_mut.contains("if (marked.count === 0) return;"));

    let (_, m) = fixture_mutants_in("src/guards.ts", "idempotencyMarkerUsedLaterNotASite");
    assert!(
        m.iter()
            .all(|x| x.operator != Operator::DropIdempotencyMarker),
        "marker whose binding is referenced later must not be dropped: {m:#?}"
    );

    // widen-status-list: non-terminal target vs terminal target.
    let (gsrc, m) = fixture_mutants_in("src/guards.ts", "widenStatusListEnum");
    let widen: Vec<&Mutant> = m
        .iter()
        .filter(|x| x.operator == Operator::WidenStatusList)
        .collect();
    assert_eq!(widen.len(), 1, "{m:#?}");
    assert!(
        widen[0]
            .apply(&gsrc)
            .contains("[OrderStatus.PENDING, OrderStatus.PAID, OrderStatus.SHIPPED]")
    );

    let (gsrc, m) = fixture_mutants_in("src/guards.ts", "widenStatusListTerminalTarget");
    let widen: Vec<&Mutant> = m
        .iter()
        .filter(|x| x.operator == Operator::WidenStatusList)
        .collect();
    assert_eq!(widen.len(), 1, "{m:#?}");
    assert!(
        widen[0]
            .apply(&gsrc)
            .contains("['PENDING', 'PAID', 'SHIPPED']")
    );

    // change-lock-key: helper call site + direct SQL prefix.
    let (wsrc, m) = fixture_mutants_in("src/wrappers.ts", "changeLockKeyViaHelper");
    assert_eq!(m.len(), 1, "{m:#?}");
    assert_eq!(m[0].operator, Operator::ChangeLockKey);
    assert!(
        m[0].apply(&wsrc)
            .contains("await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${id}))`;")
    );

    let (wsrc, m) = fixture_mutants_in("src/wrappers.ts", "changeLockKeyDirectSqlPrefix");
    let clk: Vec<&Mutant> = m
        .iter()
        .filter(|x| x.operator == Operator::ChangeLockKey)
        .collect();
    assert_eq!(clk.len(), 1, "{m:#?}");
    assert!(
        clk[0]
            .apply(&wsrc)
            .contains("SELECT pg_advisory_xact_lock(hashtext('mutated:' || ${id}))")
    );

    // unwrap-transaction: explicit-client wrapper and ambient wrapper.
    let (wsrc, m) = fixture_mutants_in("src/wrappers.ts", "unwrapExplicitWrapper");
    assert_eq!(m.len(), 1, "{m:#?}");
    assert_eq!(m[0].operator, Operator::UnwrapTransaction);
    assert!(m[0].apply(&wsrc).contains("})(prisma);"));

    let (wsrc, m) = fixture_mutants_in("src/wrappers.ts", "unwrapAmbientWrapper");
    assert_eq!(m.len(), 1, "{m:#?}");
    assert_eq!(m[0].operator, Operator::UnwrapTransaction);
    assert!(m[0].apply(&wsrc).contains("})();"));

    // move-write-after-commit: expression-body and block-body hooks.
    let (wsrc, m) = fixture_mutants_in("src/wrappers.ts", "moveWriteIntoAfterCommit");
    let mv: Vec<&Mutant> = m
        .iter()
        .filter(|x| x.operator == Operator::MoveWriteAfterCommit)
        .collect();
    assert_eq!(mv.len(), 1, "{m:#?}");
    assert!(mv[0].apply(&wsrc).contains(
        "afterCommit(async () => { await db.notify(id); await db.setStatus(id, 'CANCELLED'); })"
    ));

    let (wsrc, m) = fixture_mutants_in("src/wrappers.ts", "moveWriteIntoBlockAfterCommit");
    let mv: Vec<&Mutant> = m
        .iter()
        .filter(|x| x.operator == Operator::MoveWriteAfterCommit)
        .collect();
    assert_eq!(mv.len(), 1, "{m:#?}");
    assert!(
        mv[0]
            .apply(&wsrc)
            .contains("await db.setStatus(id, 'CANCELLED'); }")
    );
}

#[test]
fn fixture_output_order_is_by_file_then_offset_then_operator() {
    let mutants = generate(&fixture_dir()).expect("generate");
    let mut files: Vec<String> = mutants.iter().map(|m| m.at.file.clone()).collect();
    files.dedup();
    assert_eq!(
        files,
        vec![
            "src/guards.ts",
            "src/locks.ts",
            "src/nosemi.ts",
            "src/transactions.ts",
            "src/wrappers.ts",
            "src/writes.ts"
        ]
    );
}

fn temp_site_project(tag: &str, toml: &str, source: &str) -> (PathBuf, String, Vec<Mutant>) {
    let dir = std::env::temp_dir().join(format!("anabasis-site-edge-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src")).expect("src dir");
    fs::write(
        dir.join("prisma/schema.prisma"),
        "datasource db {\n\
           provider = \"postgresql\"\n\
         }\n\
         enum OrderStatus {\n\
           PENDING\n\
           PAID\n\
           SHIPPED\n\
           CANCELLED\n\
         }\n\
         model Order {\n\
           id     String      @id\n\
           status OrderStatus @default(PENDING)\n\
         }\n\
         model ProcessedEvent {\n\
           id String @id\n\
         }\n",
    )
    .expect("schema");
    if !toml.is_empty() {
        fs::write(dir.join("anabasis.toml"), toml).expect("toml");
    }
    let file = dir.join("src/case.ts");
    fs::write(&file, source).expect("source");
    let mutants = generate(&dir).expect("generate");
    for m in &mutants {
        let mutated = m.apply(source);
        assert_parses(&mutated, &file, &format!("{tag}/{}", m.operator.name()));
    }
    let _ = fs::remove_dir_all(&dir);
    (file, source.to_owned(), mutants)
}

#[test]
fn drop_status_check_handles_parenthesized_or_arms_and_skips_else() {
    let src = "\
export async function leftParen(prisma: any, id: string) {
  const order = await prisma.order.findUniqueOrThrow({ where: { id } });
  if ((order.status !== 'PAID') || !order.id) return;
  return order;
}
export async function rightParen(prisma: any, id: string) {
  const order = await prisma.order.findUniqueOrThrow({ where: { id } });
  if (!order || (order.status !== 'PAID')) return;
  return order;
}
export async function nestedParenOr(prisma: any, id: string, a: boolean, b: boolean) {
  const order = await prisma.order.findUniqueOrThrow({ where: { id } });
  if (!a || (b || order.status !== 'PAID')) return;
  return order;
}
export async function withElse(prisma: any, id: string) {
  const order = await prisma.order.findUniqueOrThrow({ where: { id } });
  if (order.status !== 'PAID') { return; } else { return order; }
}
";
    let (_, _, mutants) = temp_site_project("paren-or", "", src);
    let checks: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::DropStatusCheck)
        .collect();
    // Only leftParen and rightParen produce sites; nestedParenOr and withElse are skipped.
    assert_eq!(checks.len(), 2, "{checks:#?}");
    let norm0 = checks[0]
        .apply(src)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let norm1 = checks[1]
        .apply(src)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(norm0.contains("if ( !order.id) return;"), "{norm0}");
    assert!(norm1.contains("if (!order ) return;"), "{norm1}");
}

#[test]
fn drop_count_check_skips_readonly_var_decl_and_else_but_keeps_destructured_prior_write() {
    let src = "\
export async function readonlyVarAfterCount(prisma: any, id: string) {
  const res = await prisma.order.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'PAID' } });
  if (res.count === 0) throw new Error('missing');
  const row = await prisma.order.findUniqueOrThrow({ where: { id } });
  return row;
}
export async function countWithElse(prisma: any, id: string) {
  const res = await prisma.order.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'PAID' } });
  if (res.count === 0) { return; } else { await prisma.order.update({ where: { id }, data: { status: 'SHIPPED' } }); }
}
export async function destructuredPriorWrite(tx: any, id: string) {
  await tx.order.update({ where: { id }, data: { status: 'PAID' } });
  const { count } = await tx.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  if (count === 0) throw new Error('rollback');
}
";
    let (_, _, mutants) = temp_site_project("count-edge", "", src);
    let counts: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::DropCountCheck)
        .collect();
    assert_eq!(counts.len(), 1, "{counts:#?}");
    assert!(counts[0].what.contains("count === 0"), "{:#?}", counts[0]);
}

#[test]
fn widen_status_list_handles_trailing_comma_and_line_comment() {
    let src = "\
export async function trailingCommaComment(prisma: any, id: string) {
  return prisma.order.updateMany({
    where: {
      id,
      status: {
        in: [
          'PENDING', // initial
        ],
      },
    },
    data: { status: 'PAID' },
  });
}
";
    let (_, _, mutants) = temp_site_project(
        "widen-comment",
        "[entities.Order]\nterminal = [\"SHIPPED\", \"CANCELLED\"]\n",
        src,
    );
    let widen: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::WidenStatusList)
        .collect();
    assert_eq!(widen.len(), 1, "{widen:#?}");
    assert!(widen[0].apply(src).contains("'PAID'"));
}

#[test]
fn unwrap_transaction_respects_qualified_wrappers_and_non_client_receivers() {
    let src = "\
class PrismaClient {}
class DatabaseService extends PrismaClient {
  runTransaction(fn: (tx: PrismaClient) => Promise<void>) { return fn(this); }
}
class TransactionsService {
  run(fn: () => Promise<void>) { return fn(); }
}
class Worker {
  run(fn: () => Promise<void>) { return fn(); }
}
class TxWrapperService {
  withTx(fn: (tx: PrismaClient) => Promise<void>) { return fn(new PrismaClient()); }
}
export class OrderService {
  constructor(
    private readonly db: DatabaseService,
    private readonly txSvc: TransactionsService,
    private readonly worker: Worker,
    private readonly wrapperSvc: TxWrapperService,
  ) {}
  async okQualified() {
    return this.txSvc.run(async () => {});
  }
  async skippedUnrelatedRun(store: any, tx: PrismaClient) {
    await this.worker.run(async () => {});
    await store.run(tx, async () => {});
  }
  async okClientSubclass() {
    return this.db.runTransaction(async (tx) => {
      await tx;
    });
  }
  async skippedNonClientForm3() {
    return this.wrapperSvc.withTx(async (tx) => {
      await tx;
    });
  }
}
";
    let (_, _, mutants) = temp_site_project(
        "wrapper-qual",
        "[transactions]\nwrappers = [\"TransactionsService.run\", \"runTransaction\", \"withTx\"]\nambient = [\"TransactionsService\"]\n",
        src,
    );
    let unwraps: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::UnwrapTransaction)
        .collect();
    // Only `this.txSvc.run` (Form 1, qualified match) and `this.db.runTransaction`
    // (Form 3, client subclass receiver) should match.
    assert_eq!(unwraps.len(), 2, "{unwraps:#?}");
    assert!(
        unwraps[0].what.contains("this.txSvc.run"),
        "{:#?}",
        unwraps[0]
    );
    assert!(
        unwraps[1].what.contains("this.db.runTransaction"),
        "{:#?}",
        unwraps[1]
    );
}

#[test]
fn move_write_after_commit_parenthesizes_low_prec_and_skips_return_or_shadow() {
    let src = "\
export async function lowPrecExpr(db: any, ok: boolean, id: string) {
  return db.runTransaction(async () => {
    await db.setStatus(id, 'CANCELLED');
    await db.afterCommit(() => ok && db.notify(id));
  });
}
export async function blockWithReturn(db: any, id: string) {
  return db.runTransaction(async () => {
    await db.setStatus(id, 'CANCELLED');
    await db.afterCommit(async () => {
      return db.notify(id);
    });
  });
}
export async function blockWithShadowedLocal(db: any, id: string) {
  return db.runTransaction(async () => {
    await db.setStatus(id, 'CANCELLED');
    await db.afterCommit(async () => {
      const id = 'other';
      await db.notify(id);
    });
  });
}
";
    let (_, _, mutants) = temp_site_project(
        "move-edge",
        "[transactions]\nwrappers = [\"runTransaction\"]\nambient = [\"Database\"]\n",
        src,
    );
    let moves: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::MoveWriteAfterCommit)
        .collect();
    assert_eq!(moves.len(), 1, "{moves:#?}");
    assert!(
        moves[0]
            .apply(src)
            .contains("await (ok && db.notify(id)); await db.setStatus(id, 'CANCELLED');"),
        "{}",
        moves[0].apply(src)
    );
}

#[test]
fn change_lock_key_helper_unwraps_template_arg_without_nesting_and_handles_escaped_sql_quotes() {
    let src = "\
async function lockKey(tx: any, key: string) {
  await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${key}))`;
}
export async function helperWithTemplateArg(tx: any, id: string) {
  await lockKey(tx, `account:${id}`);
}
export async function directEscapedSqlQuote(tx: any, id: string) {
  await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext('acct''s:' || ${id}))`;
}
";
    let (_, _, mutants) = temp_site_project("lock-edge", "", src);
    let keys: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::ChangeLockKey)
        .collect();
    assert_eq!(keys.len(), 2, "{keys:#?}");
    let m0 = keys[0].apply(src);
    assert!(
        m0.contains("SELECT pg_advisory_xact_lock(hashtext(${id}))") && !m0.contains("mutated:${`"),
        "expected unnested key strip, got:\n{m0}"
    );
    let m1 = keys[1].apply(src);
    assert!(
        m1.contains("SELECT pg_advisory_xact_lock(hashtext('mutated:' || ${id}))"),
        "expected full escaped SQL literal replaced, got:\n{m1}"
    );
}
