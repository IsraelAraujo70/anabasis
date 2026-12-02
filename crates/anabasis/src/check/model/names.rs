//! Escaped local field names and report labels for binds, inputs, outcomes,
//! deltas, pending counts, and advisory keys.

use crate::ir::{Key, KeyPart};

/// The local field holding a run's uncommitted rows counted by counter `i`.
pub fn pend_field(i: usize) -> String {
    format!("pend{}", i + 1)
}

/// The local field holding what the run's transaction added to the related
/// rows' number `field`, until it commits.
pub fn delta_field(field: &str) -> String {
    format!("dlt_{}", escape(field))
}

/// A TLA+ field name for a bind: letters and digits as they are, `_` as
/// `__`, anything else as `_<hex>_`, so two binds never share a field.
/// The bind of the read that stands for the `i`-th relation filter of write
/// `bind` on this model's entity. `@` is in no name of the IR.
pub(super) fn related_bind(bind: &str, i: usize) -> String {
    format!("{bind}@{i}")
}

pub(super) fn bind_field(name: &str) -> String {
    format!("b_{}", escape(name))
}

/// The local field holding numeric field `field` of what read `bind` saw.
/// Distinct from every other field: an escaped name holds `_f_` only for
/// U+000F, which no name of the IR has.
pub(super) fn num_field(bind: &str, field: &str) -> String {
    format!("{}_f_{}", bind_field(bind), escape(field))
}

/// The local field holding input `name`.
pub(super) fn outcome_field(name: &str) -> String {
    format!("o_{}", escape(name))
}

pub(super) fn input_field(name: &str) -> String {
    format!("i_{}", escape(name))
}

fn escape(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        match c {
            c if c.is_ascii_alphanumeric() => out.push(c),
            '_' => out.push_str("__"),
            c => out.push_str(&format!("_{:x}_", c as u32)),
        }
    }
    out
}

pub(super) fn listed_field(name: &str) -> String {
    let mut f = bind_field(name);
    f.replace_range(0..1, "m");
    f
}

/// How an advisory key reads in a report: `hashtext('account:' || Account.id)`.
pub fn key_label(key: &Key) -> String {
    let Key::Known { func, parts } = key else {
        return "an unknown key".into();
    };
    let body = parts
        .iter()
        .map(|p| match p {
            KeyPart::Text(t) => format!("'{t}'"),
            KeyPart::Row { row, field, .. } => format!("{row}.{field}"),
        })
        .collect::<Vec<_>>()
        .join(" || ");
    match func {
        Some(f) => format!("{f}({body})"),
        None => body,
    }
}

#[cfg(test)]
mod tests {
    use super::bind_field;

    #[test]
    fn two_binds_never_share_a_field() {
        let names = ["order_2", "order#2", "due[]", "due__", "a_b", "a__b"];
        let fields: std::collections::BTreeSet<String> =
            names.iter().map(|n| bind_field(n)).collect();
        assert_eq!(fields.len(), names.len(), "{fields:?}");
    }
}
