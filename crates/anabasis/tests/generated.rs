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
    ]
    .into();
    assert_eq!(got, want);
}
