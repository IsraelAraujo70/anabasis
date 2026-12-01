//! `generated` in the IR: a unique field whose value is made when the row is
//! created, and that no create sets. The model lets no run name a row by such
//! a field before a create made it, so a field wrongly listed here hides real
//! races: every way the code can set it must take it off the list.

use std::collections::BTreeMap;
use std::path::Path;

#[test]
fn only_ids_no_create_can_set_are_generated() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/generated-ids");
    let ir = anabasis::extract(&dir).unwrap_or_else(|e| panic!("{e:?}"));
    let got: BTreeMap<&str, Vec<&str>> = ir
        .entities
        .iter()
        .map(|e| {
            (
                e.name.as_str(),
                e.generated.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    let want: BTreeMap<&str, Vec<&str>> = [
        // Created with the default id; `ref` has no default.
        ("Order", vec!["id"]),
        // `create({ data: { id } })`.
        ("Payment", vec![]),
        // `create({ data: dto })` may carry an id.
        ("Ticket", vec![]),
        // The upsert's create part sets `code`; `id` stays generated.
        ("Invoice", vec!["id"]),
        // `deleteMany` is code the extractor does not model: anything may
        // happen to Batch rows there, creates with any id included.
        ("Batch", vec![]),
        // A constant default is known to everyone.
        ("Label", vec![]),
        // So is the next `autoincrement()`.
        ("Counter", vec![]),
        // `id: uuidv7()` in the create's own `data`, and no other create.
        ("Voucher", vec!["id"]),
        // Through a local helper, kept in a variable, or name-based: no.
        ("Coupon", vec![]),
        ("Stamp", vec![]),
        ("Token", vec![]),
        ("Charge", vec!["id"]),
        ("Refund", vec!["id"]),
        ("Transfer", vec!["id"]),
        ("Receipt", vec!["id"]),
        ("Settlement", vec!["id"]),
        ("Payout", vec!["id"]),
        ("Refill", vec!["id"]),
    ]
    .into();
    assert_eq!(got, want);
}

/// `set_later` in the IR: an optional unique field with no default that
/// nothing gives a value but a write the IR shows. The model lets no run
/// find a row by it before such a write, so every other way the field can
/// get a value must take it off the list.
#[test]
fn only_fields_nothing_but_a_write_gives_a_value_are_set_later() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/generated-ids");
    let ir = anabasis::extract(&dir).unwrap_or_else(|e| panic!("{e:?}"));
    let got: BTreeMap<&str, Vec<&str>> = ir
        .entities
        .iter()
        .filter(|e| !e.set_later.is_empty())
        .map(|e| {
            (
                e.name.as_str(),
                e.set_later.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    // Order's `ref` is required, Refund's is set by a create, Transfer's by
    // raw SQL, Receipt's is looked up by `updateMany` (a null input finds the
    // rows with none), Settlement's is a relation's key (`connect` sets it),
    // Payout's is looked up with its id too (an `undefined` reference is
    // dropped), Refill's with a compound unique key too; only Charge's is
    // given by an update alone.
    let want: BTreeMap<&str, Vec<&str>> = [("Charge", vec!["providerRef"])].into();
    assert_eq!(got, want);
    let sets = |name: &str| -> Vec<Vec<String>> {
        ir.processes
            .iter()
            .flat_map(|p| &p.body)
            .filter_map(|op| match op {
                anabasis::ir::Op::Write { entity, sets, .. } if entity == name => {
                    Some(sets.clone())
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(sets("Charge"), vec![vec!["providerRef".to_owned()]]);
    // The update was read before the lookup that took the field off.
    assert_eq!(sets("Receipt"), vec![Vec::<String>::new(), Vec::new()]);
}
