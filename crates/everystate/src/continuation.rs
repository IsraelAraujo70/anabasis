//! `-continue`: the search reports a step that violates an invariant or an action property and goes on
//! (ARCHITECTURE.md, "Going on after a violation"; TLC: Worker.doNextCheckInvariants, doNextCheckImplied).
use crate::checker::{fp_sum, CheckResult, Checker, Events, IdStore, TraceStep};
use crate::eval::{StateData, StateRef};
use crate::intern::{Fail, R};
use std::collections::HashMap;
use std::rc::Rc;

/// What the search keeps from one violation to the next.
#[derive(Default)]
pub(crate) struct Continuation {
    /// the initial states, where the search releases its states
    pub(crate) inits: IdStore,
    /// Per level, released states found again, by number: the one on the last behaviour and the others
    /// with its parent. Violations come in the order of the states, so all those of one level expand
    /// no ancestor twice, however many successors it has.
    siblings: Vec<HashMap<u32, StateRef>>,
    /// `-coverage`: per level, the state on the last behaviour and how many successors each action gives it
    generated: Vec<(i64, Vec<(usize, u64)>)>,
    /// The state the last violation came from, and for each of its violating successors (by the
    /// fingerprint of all variables) the first action that gave it.
    from: usize,
    first_action: HashMap<u64, usize>,
    /// On a worker: a step of the state it is expanding violates something.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) met: std::cell::Cell<bool>,
    /// On the main thread: the states of the level that the workers said so of (`report_marked`).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) marked: std::collections::BTreeSet<usize>,
}

/// What a successor was to the search when it met it.
#[derive(PartialEq)]
enum Met {
    New(u32),
    Seen,
    /// outside the constraints
    Outside,
}

impl Checker<'_> {
    /// What the search does with the result `r` of a step from state `sid`: it ends with it, unless that
    /// is a violation it goes on after (`Checker::violation`), which is reported here.
    #[cold]
    pub(crate) fn go_on(&mut self, r: CheckResult, sid: usize, events: &mut dyn Events) -> Option<CheckResult> {
        if !r.continued {
            return Some(r);
        }
        self.aside(|ck| ck.report(r, sid, events))
    }

    /// Runs `f` and puts back what the search has in the evaluator; a result when `f` fails.
    fn aside(&mut self, f: impl FnOnce(&mut Self) -> R<()>) -> Option<CheckResult> {
        let (level, extra) = (self.cur_level, self.ev.extra_generated.get());
        let done = f(self);
        self.set_level(level);
        self.ev.extra_generated.set(extra);
        done.err().map(|e| self.not_rebuilt(&e))
    }

    /// Something looks at the behaviour of the next violation.
    fn wanted(&self, events: &dyn Events) -> bool {
        events.wants_violation() || self.cover.is_some()
    }

    /// Reports the violation `r`, whose trace is its last step, with the behaviour up to state `sid`
    /// in front of that.
    fn report(&mut self, mut r: CheckResult, sid: usize, events: &mut dyn Events) -> R<()> {
        if !self.wanted(events) {
            return Ok(());
        }
        let mut last = r.trace.take().and_then(|mut t| t.pop()).expect("a violation has its last step");
        // (a copy: the search uses the buffer of a successor again)
        last.state = StateData::new(last.state.snapshot(self.model.vars.len()));
        // TLC names the step after the first action that gives its state (Tool.getState), and the step
        // by that action has been reported before this one
        if std::mem::replace(&mut self.cont.from, sid) != sid {
            self.cont.first_action = HashMap::new();
        }
        if let Ok(fp) = last.state.with(|v| fp_sum(v)) {
            last.action = last.action.map(|a| *self.cont.first_action.entry(fp).or_insert(a));
        }
        let mut trace = self.behaviour(sid)?;
        trace.push(last);
        self.cover_again(&trace);
        r.trace = Some(trace);
        events.violation(self.model, r);
        Ok(())
    }

    /// `trace_to` with the released states found again (the ones `rebuild_trace` finds).
    fn behaviour(&mut self, sid: usize) -> R<Vec<TraceStep>> {
        let mut trace = self.trace_to(sid);
        if Rc::ptr_eq(&trace[0].state, &self.empty) {
            trace[0].state = self.cont.inits.state(trace[0].id as usize);
        }
        self.cont.siblings.resize_with(trace.len(), HashMap::new);
        for j in 1..trace.len() {
            if !Rc::ptr_eq(&trace[j].state, &self.empty) {
                continue;
            }
            let id = trace[j].id as u32;
            if !self.cont.siblings[j].contains_key(&id) {
                let steps = self.steps_again(&trace[j - 1])?;
                self.cont.siblings[j] = steps.into_iter().filter_map(|(t, _, met)| if let Met::New(id) = met { Some((id, t)) } else { None }).collect();
            }
            trace[j].state = self.cont.siblings[j].get(&id).cloned().ok_or_else(|| Fail::Check { status: "error", message: format!("state {} of the trace was not found again", j + 1) })?;
        }
        Ok(trace)
    }

    /// `-coverage`: what TLC counts when it generates `trace` again to print it (see `cover_replay`).
    /// Nothing where an action may have an effect: that would change the rest of the search.
    fn cover_again(&mut self, trace: &[TraceStep]) {
        let actions = &self.model.actions;
        let Some(mut tally) = self.cover.take_if(|_| self.lean || actions.iter().all(|a| crate::compile::same_again_in(a.e, &a.ctx))) else { return };
        *tally.init_again.get_mut() += (trace.len() > 2) as u64;
        let of = self.tlc_actions();
        self.cont.generated.resize(trace.len() - 1, (-1, vec![]));
        for (j, step) in trace.windows(2).enumerate() {
            if self.cont.generated[j].0 != step[0].id {
                let mut acts = vec![];
                // (an action that cannot be evaluated is the search's to report)
                let _ = self.successors_again(&step[0].state, &mut vec![], &mut acts);
                self.cont.generated[j] = (step[0].id, acts.chunk_by(|a, b| a == b).map(|run| (run[0] as usize, run.len() as u64)).collect());
            }
            for &(a, n) in self.cont.generated[j].1.iter().filter(|(a, _)| step[1].action.is_some_and(|by| of[*a] <= of[by])) {
                tally.generated[a] += n;
            }
        }
        self.cover = Some(tally);
    }

    /// The successors of a state the search has expanded, in its order, each with its action.
    fn steps_again(&mut self, from: &TraceStep) -> R<Vec<(StateRef, usize, Met)>> {
        let (m, sid, s) = (self.model, from.id as u32, &from.state);
        let lvl = self.level_of(sid as usize);
        let (mut succs, mut acts) = (vec![], vec![]);
        self.set_level(lvl);
        self.successors_again(s, &mut succs, &mut acts)?;
        // the new states, in the order they were met
        let new: Vec<_> = self.origins.found_from(sid as usize).collect();
        let mut next = 0;
        let mut steps = vec![];
        for (t, a) in succs.into_iter().zip(acts) {
            self.set_level(lvl + 1);
            let mut inside = self.eval_constraints(&t, None)?;
            self.set_level(lvl);
            for c in &m.action_constraints {
                inside = inside && self.eval_pred(c, s, Some(&t))?;
            }
            self.set_level(lvl + 1);
            let met = if !inside {
                Met::Outside
            } else if next < new.len() && Some(self.fingerprint(&t)?) == new[next].1.fp {
                next += 1;
                Met::New(new[next - 1].0 as u32)
            } else {
                Met::Seen
            };
            steps.push((t, a as usize, met));
        }
        Ok(steps)
    }

    /// Reports the violations on the steps of the expanded states that the workers marked, as the
    /// sequential search would have; a result when that fails.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn report_marked(&mut self, events: &mut dyn Events) -> Option<CheckResult> {
        while let Some(&sid) = self.cont.marked.first().filter(|&&sid| sid < self.head && self.wanted(events)) {
            self.cont.marked.pop_first();
            if let Some(r) = self.aside(|ck| ck.report_steps(sid, events)) {
                return Some(r);
            }
        }
        None
    }

    /// `report_marked` for state `sid`. A worker cannot tell whether a successor is new, so the steps are
    /// taken and checked again. That has no effect: a worker hands back a state where it would.
    #[cfg(not(target_arch = "wasm32"))]
    fn report_steps(&mut self, sid: usize, events: &mut dyn Events) -> R<()> {
        let (m, lvl) = (self.model, self.level_of(sid));
        let from = self.behaviour(sid)?.pop().expect("a behaviour has a state");
        for (t, a, met) in self.steps_again(&from)? {
            self.set_level(lvl + 1);
            if let Some((i, holds)) = (met != Met::Seen).then(|| self.broken_invariant(&t, None)).flatten() {
                holds?;
                self.report(self.violation("invariant", &m.invariants[i], sid, &t, a, -1), sid, events)?;
            }
            self.set_level(lvl);
            for p in &m.implied_actions {
                if !self.eval_pred(p, &from.state, Some(&t))? {
                    self.report(self.violation("action-property", p, sid, &t, a, -1), sid, events)?;
                    break;
                }
            }
        }
        Ok(())
    }
}
