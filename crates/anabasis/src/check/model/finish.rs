//! Turning a process's specialized control-flow graph into its final
//! [`Proc`], with live local fields and reset sets.

use std::collections::{BTreeMap, BTreeSet};

use super::graph::any_stmt;
use super::names::{outcome_field, pend_field};
use super::proc::{Assign, Class, END, G, ProcCompiler, RawStep, SNode};
use super::{
    Action, DELIVERED, Field, FieldKind, Heard, KNOWN, Micro, Proc, Stamp, StmtKind, TOOK,
};
use crate::check::run::Over;
use crate::ir::LeaseKind;

impl<'m> ProcCompiler<'m> {
    pub(super) fn finish(
        mut self,
        pid: usize,
        process: &'m crate::ir::Process,
    ) -> Result<Option<Proc>, Over> {
        let (id, body) = (process.id.as_str(), process.body.as_slice());
        self.callback = process
            .callback
            .as_ref()
            .filter(|cb| self.provider(&cb.provider).is_some());
        let mut by_loop = BTreeMap::new();
        self.classes(body, &mut by_loop);
        let mut top_set = by_loop.remove(&None).unwrap_or_default();
        top_set.extend(self.delivered_class());
        let top: Vec<Class> = top_set.into_iter().collect();
        // Before the count of cases is computed, which 64 classes overflow.
        self.within(top.len())?;
        let mut entries = Vec::new();
        for bits in 0..(1u64 << top.len()) {
            self.within(top.len())?;
            let assign: Assign = top
                .iter()
                .enumerate()
                .map(|(i, c)| (c.clone(), bits & (1 << i) != 0))
                .collect();
            let mut block = self.specialize(body, &assign);
            if let Some(over) = self.over.take() {
                return Err(over);
            }
            if any_stmt(&block, &|_| true) {
                // A callback's outcome is what the provider says when the
                // run starts.
                if let Some(cb) = self.callback {
                    let provider = self.provider(&cb.provider).expect("filtered above");
                    let from = self.source(provider, &cb.row, &assign, false);
                    let field = outcome_field(&cb.outcome);
                    block.insert(0, SNode::Hear { field, from });
                }
                // A run fed by the outbox about the tracked row is for one
                // of its messages a committed transaction wrote.
                if self.delivered_here(&assign) {
                    block.insert(
                        0,
                        SNode::Hear {
                            field: DELIVERED.into(),
                            from: Heard::Delivered,
                        },
                    );
                }
                entries.push(self.flatten(&block, END, None));
            }
        }
        if entries.is_empty() {
            return Ok(None);
        }
        // The backward slice of a user promise: a process that writes
        // nothing the promise names (only reads or locks) changes no state
        // the promise is about. Leaving it out drops only its locks, which
        // adds interleavings and keeps the contract.
        let effects = self.stmts.iter().any(|s| {
            matches!(
                s.kind,
                StmtKind::Create { .. }
                    | StmtKind::Write { .. }
                    | StmtKind::Havoc
                    | StmtKind::Child { .. }
                    | StmtKind::Event { .. }
                    | StmtKind::Message
                    | StmtKind::Claim { .. }
                    | StmtKind::CountHavoc { .. }
                    | StmtKind::MsgHavoc
            )
        });
        if self.mode.promise && !effects {
            return Ok(None);
        }
        // Inputs fixed for the run take their values when it starts.
        let mut start: Vec<String> = self
            .inputs
            .values()
            .filter(|(_, lp)| lp.is_none())
            .map(|(f, _)| f.clone())
            .collect();
        start.extend(self.slots_chosen_in(None));
        let mut steps: Vec<RawStep> = Vec::new();
        for &entry in &entries {
            for (mut pre, target) in self.paths(entry) {
                if !start.is_empty() {
                    pre.insert(
                        0,
                        Micro::Choose {
                            fields: start.clone(),
                        },
                    );
                }
                // A run that reaches its end without a statement did nothing.
                let Some(t) = target else { continue };
                let G::Stmt { stmt, .. } = &self.graph[t] else {
                    unreachable!("paths stop at statements")
                };
                for (outcome, throws) in Self::outcomes(&self.stmts[*stmt]) {
                    for (post, to) in self.continuations(t, outcome, throws) {
                        let mut micro = pre.clone();
                        micro.extend(post);
                        steps.push((None, *stmt, micro, to));
                    }
                }
            }
        }
        // Steps from every statement node some step stops at.
        let mut todo: Vec<usize> = steps.iter().filter_map(|s| s.3).collect();
        let mut done = BTreeSet::new();
        while let Some(t) = todo.pop() {
            if !done.insert(t) {
                continue;
            }
            let G::Stmt { stmt, .. } = &self.graph[t] else {
                unreachable!("steps stop at statements")
            };
            for (outcome, throws) in Self::outcomes(&self.stmts[*stmt]) {
                for (micro, to) in self.continuations(t, outcome, throws) {
                    todo.extend(to);
                    steps.push((Some(t), *stmt, micro, to));
                }
            }
        }
        // The local record holds only the fields some step reads.
        let mut used = BTreeSet::new();
        let promise = self.mode.promise;
        // A run of a fenced lease remembers that it took the lease.
        if self.mode.lease.is_some_and(|l| l.kind == LeaseKind::Fenced)
            && self.stmts.iter().any(|s| {
                matches!(
                    s.kind,
                    StmtKind::Create {
                        stamp: Some(Stamp::Now | Stamp::Any),
                        ..
                    } | StmtKind::Write {
                        stamp: Some(Stamp::Now | Stamp::Any),
                        ..
                    } | StmtKind::Havoc
                )
            })
        {
            used.insert(TOOK.to_owned());
        }
        for (_, _, micro, _) in &steps {
            for m in micro {
                match m {
                    Micro::Branch { cond, narrows, .. } => {
                        cond.fields(&mut used);
                        if !narrows.is_empty() {
                            used.insert(KNOWN.to_owned());
                        }
                    }
                    Micro::IterStart {
                        element: Some((f, _)),
                        ..
                    } => {
                        used.insert(f.clone());
                        if !promise {
                            used.insert(KNOWN.to_owned());
                        }
                    }
                    Micro::Run { stmt, .. } => match &self.stmts[*stmt].kind {
                        StmtKind::Read {
                            slot,
                            pick: false,
                            matches,
                            ..
                        } => {
                            used.extend(slot.clone());
                            for (_, _, e) in matches {
                                e.fields(&mut used);
                            }
                        }
                        StmtKind::Read { matches, .. } => {
                            for (_, _, e) in matches {
                                e.fields(&mut used);
                            }
                        }
                        StmtKind::LockRow { slot, .. } | StmtKind::LockKey { slot, .. } => {
                            used.extend(slot.clone());
                        }
                        StmtKind::LockVal { value, .. } => value.fields(&mut used),
                        StmtKind::Write {
                            matches,
                            set,
                            slot,
                            same_as,
                            ..
                        } => {
                            used.extend(slot.clone());
                            used.extend(same_as.iter().cloned());
                            for (_, _, e) in matches {
                                e.fields(&mut used);
                            }
                            for (_, u) in set {
                                u.expr().fields(&mut used);
                            }
                            if !promise {
                                used.insert(KNOWN.to_owned());
                            }
                        }
                        StmtKind::Create { set, .. } => {
                            for (_, e) in set {
                                e.fields(&mut used);
                            }
                        }
                        StmtKind::Havoc if !promise => {
                            used.insert(KNOWN.to_owned());
                        }
                        StmtKind::Child { counter } if self.stmts[*stmt].in_tx => {
                            used.insert(pend_field(*counter));
                        }
                        StmtKind::Event { key: Some(e), .. } => e.fields(&mut used),
                        StmtKind::Claim { .. } => {
                            used.insert(DELIVERED.to_owned());
                        }
                        _ => {}
                    },
                    Micro::Hear {
                        from: Heard::Delivered,
                        ..
                    } => {
                        used.insert(DELIVERED.to_owned());
                    }
                    _ => {}
                }
            }
        }
        // A transaction's pending changes to related rows' numbers.
        used.extend(self.all_deltas());
        for stmt in &mut self.stmts {
            if let StmtKind::Read { field, .. }
            | StmtKind::ReadMany { field, .. }
            | StmtKind::Write { field, .. }
            | StmtKind::Claim { field } = &mut stmt.kind
                && field.as_ref().is_some_and(|f| !used.contains(f))
            {
                *field = None;
            }
            if let StmtKind::Read {
                nums, slot, pick, ..
            } = &mut stmt.kind
            {
                nums.retain(|(_, f)| used.contains(f));
                // A row nothing names again: the read finds any of them.
                if *pick && slot.as_ref().is_some_and(|f| !used.contains(f)) {
                    *slot = None;
                    *pick = false;
                }
            }
        }
        let live = self.liveness();
        let actions = steps
            .into_iter()
            .enumerate()
            .map(|(i, (from, stmt, mut micro, to))| {
                for m in &mut micro {
                    match m {
                        Micro::IterStart { resets, choose, .. } => {
                            resets.retain(|f| used.contains(f));
                            choose.retain(|f| used.contains(f));
                        }
                        Micro::Choose { fields } => fields.retain(|f| used.contains(f)),
                        _ => {}
                    }
                }
                micro.retain(|m| match m {
                    Micro::Choose { fields } => !fields.is_empty(),
                    // A word no test reads changes nothing, and an honest
                    // callback that waits for the provider only removes
                    // behaviours: both left out.
                    // A delivery stays: the run needs a message to exist.
                    Micro::Hear {
                        from: Heard::Delivered,
                        ..
                    } => true,
                    Micro::Hear { field, .. } => used.contains(field),
                    _ => true,
                });
                let resets = used
                    .iter()
                    .filter(|f| to.is_none_or(|t| !live[t].contains(*f)))
                    .cloned()
                    .collect();
                Action {
                    id: i + 1,
                    from,
                    stmt,
                    micro,
                    to,
                    resets,
                }
            })
            .collect();
        let fields = used
            .into_iter()
            .map(|name| {
                let kind = if name.starts_with("dlt_") {
                    FieldKind::Delta
                } else if name == KNOWN {
                    FieldKind::Known
                } else if name == TOOK {
                    FieldKind::Took
                } else if name.starts_with("m_") {
                    FieldKind::Listed
                } else if self.id_inputs.contains(&name) {
                    FieldKind::Id
                } else if self.slots.values().any(|(f, _)| *f == name) {
                    FieldKind::Slot
                } else if name == DELIVERED {
                    FieldKind::Msg
                } else if name.starts_with("pend") {
                    FieldKind::Pend
                } else if self.heard.values().any(|f| *f == name) || name.starts_with("o_") {
                    FieldKind::Outcome
                } else if self.inputs.values().any(|(f, _)| *f == name) {
                    FieldKind::Input
                } else if self.num_fields.contains(&name) {
                    FieldKind::Num
                } else {
                    FieldKind::Bind
                };
                Field { name, kind }
            })
            .collect();
        Ok(Some(Proc {
            pid,
            id: id.into(),
            stmts: self.stmts,
            fields,
            actions,
        }))
    }
}
