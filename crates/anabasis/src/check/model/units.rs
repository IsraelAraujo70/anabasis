//! Scaled-integer units for decimals, range widening, and literal collection
//! over promises and compiled processes.

use std::collections::BTreeSet;

use super::{MAX_SPAN, Micro, NExpr, PCond, Proc, StmtKind};
use crate::ir::{Expr, Ir};

/// A Decimal may be NaN: `new Decimal('NaN')` is one, every
/// Decimal.js comparison with it is false, arithmetic with it gives NaN,
/// and Postgres stores it in a `numeric` column. A decimal model holds it
/// as this integer, which no range reaches (TLC's integers are 32-bit).
pub const NAN: i64 = -2_000_000_000;

/// The unit a model counts in: `step` units of `10^-scale`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    pub scale: u32,
    pub step: i64,
}

impl Unit {
    /// An integer literal in this unit, when it is a whole number of it.
    pub fn int(self, n: i64) -> Option<i64> {
        crate::ir::scaled(n, self.scale).and_then(|u| self.of_units(u))
    }

    /// A decimal literal in this unit, when it is a whole number of it.
    pub fn dec(self, d: &crate::ir::Dec) -> Option<i64> {
        d.units(self.scale).and_then(|u| self.of_units(u))
    }

    fn of_units(self, u: i64) -> Option<i64> {
        (u % self.step == 0).then(|| u / self.step)
    }
}

/// The range `declared` widened to each of `lits` and one past it, as far as
/// [`MAX_SPAN`] (or the declared width and a little more, when that is wider)
/// allows; the literals left without both neighbours in the range.
pub(super) fn widen(declared: (i64, i64), lits: &[i64]) -> ((i64, i64), Vec<i64>) {
    let (mut lo, mut hi) = declared;
    let limit = MAX_SPAN.max(declared.1.saturating_sub(declared.0).saturating_add(4));
    let mut sorted: Vec<i64> = lits.to_vec();
    // Nearest literals first, so a far one does not crowd out near ones.
    sorted.sort_by_key(|n| {
        (n.saturating_sub(declared.0).abs()).min(n.saturating_sub(declared.1).abs())
    });
    for n in sorted {
        let (l, h) = (lo.min(n.saturating_sub(1)), hi.max(n.saturating_add(1)));
        if h.saturating_sub(l) <= limit {
            (lo, hi) = (l, h);
        }
    }
    // A literal needs its neighbours too: `x > 30` is never true in ..30.
    let beyond: BTreeSet<i64> = lits
        .iter()
        .copied()
        .filter(|n| n.saturating_sub(1) < lo || n.saturating_add(1) > hi)
        .collect();
    ((lo, hi), beyond.into_iter().collect())
}

/// The promise with its literals in units of `10^-scale`. The promises
/// file only accepts literals that are whole units of the fields they
/// compare with (`promises.rs`), so nothing is lost.
pub(super) fn in_units(e: &Expr, unit: Unit) -> Expr {
    use crate::ir::Term;
    let term = |t: &Term| match t {
        Term::Int(n) => Term::Int(
            unit.int(*n)
                .expect("checked by the promises file or conform"),
        ),
        Term::Dec { dec } => Term::Int(
            unit.dec(dec)
                .expect("checked by the promises file or conform"),
        ),
        other => other.clone(),
    };
    // A count (of rows, of calls) is a number of things, never an amount in
    // units: neither it nor what it is compared with is scaled.
    let counted = |t: &Term| matches!(t, Term::Count { .. } | Term::Calls { .. });
    match e {
        Expr::Cmp { left, right, .. } if counted(left) || counted(right) => e.clone(),
        Expr::Cmp { left, op, right } => Expr::Cmp {
            left: term(left),
            op: *op,
            right: term(right),
        },
        Expr::Outcome { .. } => e.clone(),
        Expr::Not(e) => Expr::Not(Box::new(in_units(e, unit))),
        Expr::Ever(e) => Expr::Ever(Box::new(in_units(e, unit))),
        Expr::And(es) => Expr::And(es.iter().map(|e| in_units(e, unit)).collect()),
        Expr::Or(es) => Expr::Or(es.iter().map(|e| in_units(e, unit)).collect()),
    }
}

/// Whether every literal of a promise is a whole number of units of
/// `10^-scale`.
pub fn promise_fits(e: &Expr, unit: Unit) -> bool {
    use crate::ir::Term;
    match e {
        Expr::Cmp { left, right, .. }
            if [left, right]
                .iter()
                .any(|t| matches!(t, Term::Count { .. } | Term::Calls { .. })) =>
        {
            true
        }
        Expr::Cmp { left, right, .. } => [left, right].into_iter().all(|t| match t {
            Term::Int(n) => unit.int(*n).is_some(),
            Term::Dec { dec } => unit.dec(dec).is_some(),
            _ => true,
        }),
        Expr::Outcome { .. } => true,
        Expr::Not(e) | Expr::Ever(e) => promise_fits(e, unit),
        Expr::And(es) | Expr::Or(es) => es.iter().all(|e| promise_fits(e, unit)),
    }
}

/// Every literal of the processes that is not a whole number of units
/// of `10^-scale` (or does not fit): the model cannot hold it.
pub(super) fn off_grid(ir: &Ir, unit: Unit) -> Vec<String> {
    fn walk(v: &serde_json::Value, unit: Unit, out: &mut BTreeSet<String>) {
        match v {
            serde_json::Value::Object(o) => {
                if let (1, Some(Ok(d))) = (
                    o.len(),
                    o.get("dec")
                        .map(|d| serde_json::from_value::<crate::ir::Dec>(d.clone())),
                ) {
                    if unit.dec(&d).is_none() {
                        out.insert(d.as_str().to_owned());
                    }
                    return;
                }
                o.values().for_each(|v| walk(v, unit, out));
            }
            serde_json::Value::Array(a) => a.iter().for_each(|v| walk(v, unit, out)),
            serde_json::Value::Number(n) => {
                if let Some(n) = n.as_i64()
                    && unit.int(n).is_none()
                {
                    out.insert(n.to_string());
                }
            }
            _ => {}
        }
    }
    // One process at a time: the whole IR as a JSON value would take
    // several times its memory on a large project.
    let mut out = BTreeSet::new();
    for process in &ir.processes {
        let process = serde_json::to_value(process).expect("IR serializes");
        walk(&process, unit, &mut out);
    }
    out.into_iter().collect()
}

pub(super) fn promise_ints(e: &Expr, out: &mut Vec<i64>) {
    match e {
        Expr::Cmp { left, right, .. } => {
            for t in [left, right] {
                if let crate::ir::Term::Int(n) = t {
                    out.push(*n);
                }
            }
        }
        Expr::Outcome { .. } => {}
        Expr::Not(e) | Expr::Ever(e) => promise_ints(e, out),
        Expr::And(es) | Expr::Or(es) => es.iter().for_each(|e| promise_ints(e, out)),
    }
}

/// The integer literals of a process's statements and tests.
pub(super) fn proc_ints(proc: &Proc, out: &mut Vec<i64>) {
    let mut push = |e: &NExpr| {
        for a in e.atoms() {
            if let NExpr::Lit(n) = a {
                out.push(*n);
            }
        }
    };
    for s in &proc.stmts {
        match &s.kind {
            StmtKind::Create { set, .. } => set.iter().for_each(|(_, e)| push(e)),
            StmtKind::Write { matches, set, .. } => {
                matches.iter().for_each(|(_, _, e)| push(e));
                set.iter().for_each(|(_, u)| push(u.expr()));
            }
            _ => {}
        }
    }
    fn cond(c: &PCond, push: &mut dyn FnMut(&NExpr)) {
        match c {
            PCond::Cmp { left, right, .. } => {
                push(left);
                push(right);
            }
            PCond::Not(c) => cond(c, push),
            PCond::And(cs) | PCond::Or(cs) => cs.iter().for_each(|c| cond(c, push)),
            _ => {}
        }
    }
    for a in &proc.actions {
        for m in &a.micro {
            if let Micro::Branch { cond: c, .. } = m {
                cond(c, &mut push);
            }
        }
    }
}
