//! What the name of an action stands for.
//!
//! The checker names a step after the innermost operator it could take apart. A step it could not
//! take apart, or one written in place among named ones, gets the name of the group it is in.
//! Listing that name in `hidden_actions` would let everything in the group go unobserved, so a name
//! is accepted only when it stands for one action (see "Unobserved steps" in `docs/contract.md`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use everystate::ast::{Bound, E, K, N, Node, Res};
use everystate::eval::{Bind, C, Evaluator, base_of, cons};
use everystate::intern::{Name, name_str};
use everystate::model::{Action, Model, expr_level};
use everystate::modules::{def_level, for_children, level_of};
use everystate::value::Value;

use super::conformance::collect_declared_actions;

/// How many names a message lists.
const MAX_LISTED: usize = 12;

/// Limits for operators that take actions as arguments, which are followed again in each use. What
/// passes them is not told apart, and refused.
const MAX_DEPTH: usize = 100;
const MAX_STEPS: usize = 20_000;

/// What is written next to an expression in the same step.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Beside {
    /// Nothing, or conditions on the current state.
    Nothing,
    /// Only `UNCHANGED`.
    Unchanged,
    /// Other changes. An operator may be a helper that says how some of the variables change.
    Changes,
}

/// What an action may do.
#[derive(Clone, Default)]
struct Steps {
    /// The operators that make a step by themselves, by their body.
    named: BTreeMap<*const Node, String>,
    /// Where the steps without a name of their own are.
    unnamed: BTreeSet<String>,
    /// It is a choice between different actions.
    group: bool,
    /// It is one named operator, with nothing around it that could make it a case of something else.
    bare: bool,
}

impl Steps {
    fn unnamed(place: String) -> Self {
        let unnamed = BTreeSet::from([place]);
        Self {
            unnamed,
            ..Self::default()
        }
    }

    /// The alternatives of an `IF` or a `CASE`. One of the cases may be left to an operator.
    fn cases(all: Vec<Self>) -> Self {
        let mut out = Self {
            bare: all.iter().all(|s| s.bare),
            ..Self::default()
        };
        for steps in all {
            out.named.extend(steps.named);
            out.unnamed.extend(steps.unnamed);
            out.group |= steps.group;
        }
        out.group |= out.named.len() > 1;
        out.bare &= !out.group;
        out
    }

    /// The alternatives of a `\/`. A named operator is one action, and what is next to it another,
    /// unless it may be a helper.
    fn choice(all: Vec<Self>, beside: Beside) -> Self {
        let bare = beside != Beside::Changes && all.iter().any(|s| s.bare);
        let mut out = Self::cases(all);
        out.group |= bare && !out.unnamed.is_empty();
        out.bare &= !out.group;
        out
    }

    /// The operator that does all of it, if one does.
    fn only(&self) -> Option<&String> {
        let one = !self.group && self.named.len() == 1 && self.unnamed.is_empty();
        one.then(|| self.named.values().next()).flatten()
    }
}

/// The operators that the next-state relation reaches as steps, by name: their bodies, and the
/// values of their parameters.
pub(super) struct ActionNames<'a> {
    model: &'a Model,
    declared: Vec<String>,
    uses: BTreeMap<String, Vec<(N, C)>>,
}

impl<'a> ActionNames<'a> {
    pub(super) fn of(model: &'a Model) -> Self {
        let mut names = Self {
            model,
            declared: collect_declared_actions(model),
            uses: BTreeMap::new(),
        };
        if let Some((next, ctx)) = &model.next {
            names.uses = Walk::over(&names, next, ctx).uses;
        }
        names
    }

    /// Why `name` cannot be listed as an action that may go unobserved, if it cannot.
    pub(super) fn refusal(&self, name: &str) -> Option<String> {
        if name == self.model.next_name {
            return Some(format!(
                "'{name}' stands for every step of the model without a name of its own. Move the \
                 internal step to an operator, such as InternalRead(x) == ..., and list that \
                 operator."
            ));
        }
        if let Some(what) = self.group(name) {
            let lost = self.lost_in_group(name);
            return Some(format!(
                "{what}. Listing it would let any of them go unobserved: list the internal ones, \
                 each by its own name.{lost}"
            ));
        }
        if self.declared.iter().any(|d| d == name) {
            let known = self.uses.contains_key(name);
            return (!known).then(|| {
                format!(
                    "it cannot be told which steps '{name}' stands for: no change of a variable \
                     was found in it."
                )
            });
        }
        Some(self.lost(name).unwrap_or_else(|| {
            format!(
                "'{name}' is not an action of {}. Its actions are: {}.",
                self.model.root_name,
                self.declared.join(", ")
            )
        }))
    }

    /// What observing an action by a name that is not of one action does not tell.
    pub(super) fn warnings(&self) -> Vec<String> {
        let declared = self.declared.iter();
        let what = declared.filter_map(|name| match name == &self.model.next_name {
            true => Some(format!(
                "'{name}' stands for the steps of the model without a name of their own"
            )),
            false => self.group(name),
        });
        what.map(|what| {
            format!(
                "{what}. To observe it does not tell which of them happened, and coverage counts \
                 them as one action."
            )
        })
        .collect()
    }

    /// What the operator `name` may do, in all of its uses.
    fn steps(&self, name: &str) -> Steps {
        let uses = self.uses.get(name).into_iter().flatten();
        let all = uses.map(|(body, ctx)| Walk::new(self).steps(body, ctx, Beside::Nothing));
        Steps::choice(all.collect(), Beside::Nothing)
    }

    /// What `name` groups, if it does not stand for one action.
    fn group(&self, name: &str) -> Option<String> {
        let uses = self.uses.get(name)?;
        if uses.iter().any(|(body, _)| !std::ptr::eq(*body, uses[0].0)) {
            let places = uses.iter().map(|(body, _)| self.place(body));
            let places = Vec::from_iter(places.collect::<BTreeSet<_>>()).join(", ");
            return Some(format!(
                "'{name}' is the name of different operators ({places})"
            ));
        }
        let steps = self.steps(name);
        if !steps.group {
            return None;
        }
        let names: BTreeSet<String> = steps.named.into_values().collect();
        let mut parts = Vec::from_iter(names);
        if parts.len() > MAX_LISTED {
            let more = parts.len() - MAX_LISTED;
            parts.truncate(MAX_LISTED);
            parts.push(format!("{more} more"));
        }
        if !steps.unnamed.is_empty() {
            let unnamed = Vec::from_iter(steps.unnamed).join(", ");
            parts.push(format!("steps without a name ({unnamed})"));
        }
        Some(format!("'{name}' groups actions: {}", parts.join(", ")))
    }

    /// How to give a name to what is in the group `name` and does not have one.
    fn lost_in_group(&self, name: &str) -> String {
        let steps = self.steps(name);
        let names: BTreeSet<String> = steps.named.into_values().collect();
        let mut out = String::new();
        if !steps.unnamed.is_empty() {
            out += " Give each step without a name an operator of its own.";
        }
        let mut lost = names.iter().filter(|name| !self.declared.contains(name));
        if let Some(why) = lost.next().and_then(|name| self.lost(name)) {
            out += " ";
            out += &why;
        }
        let others: Vec<String> = lost.map(|name| format!("'{name}'")).collect();
        if !others.is_empty() {
            out += &format!(" Not actions either: {}.", others.join(", "));
        }
        out
    }

    /// Why `name`, an operator that takes part in the steps, is not the name of an action.
    fn lost(&self, name: &str) -> Option<String> {
        if let Some(called) = self.steps(name).only()
            && self.declared.contains(called)
        {
            return Some(format!(
                "'{name}' is not an action of {}: the steps of '{name}' are called '{called}'.",
                self.model.root_name
            ));
        }
        let actions = self.model.actions.iter();
        let holders: Vec<&Action> = actions
            .filter(|a| Walk::over(self, a.e, &a.ctx).uses.contains_key(name))
            .collect();
        let holder = holders.first()?;
        let within = holders.iter().map(|a| format!("'{}'", a.part_name()));
        let within = Vec::from_iter(within.collect::<BTreeSet<_>>()).join(", ");
        let lost = format!("'{name}' is not an action of {}", self.model.root_name);
        let fix = |otherwise: String| match holders
            .iter()
            .find(|a| a.part_name() == self.model.next_name || self.group(a.part_name()).is_some())
        {
            Some(_) => otherwise,
            None => "List the action it is a part of.".to_string(),
        };
        if let E::Quant { bounds, .. } = &holder.e.e {
            let ev = self.model.ev;
            let mut sets = bounds.iter().filter_map(|b| b.set.as_deref());
            let set = if sets.any(|s| expr_level(ev, s, &holder.ctx) > 0) {
                "that depends on the state"
            } else if let Ok(false) = ev.for_bindings(bounds, &holder.ctx, &mut |_| Ok(true)) {
                return Some(format!(
                    "{lost}: it is under an \\E over a set that is empty with these constants, so \
                     it never happens."
                ));
            } else {
                "that cannot be listed before the run"
            };
            let fix = fix(format!(
                "Move the \\E into an operator of its own, such as Any{name} == \\E x \\in S : \
                 {name}(x), and list that operator."
            ));
            return Some(format!(
                "{lost}: it is under an \\E over a set {set}, so its steps are called {within}. \
                 {fix}"
            ));
        }
        let fix = fix(format!("Move what is around '{name}' into it."));
        Some(format!(
            "{lost}: conditions or changes are written around it, so its steps are called \
             {within}. {fix}"
        ))
    }

    fn place(&self, e: N) -> String {
        let line = e.loc[0];
        match e.module_str() {
            Some(module) if module != self.model.root_name => format!("line {line} of {module}"),
            _ => format!("line {line}"),
        }
    }
}

/// One pass over an action. The engine says what each name stands for (`Evaluator::expand_app`), as
/// it does when it takes the next-state relation apart.
struct Walk<'a> {
    names: &'a ActionNames<'a>,
    ev: &'static Evaluator,
    uses: BTreeMap<String, Vec<(N, C)>>,
    /// What is known of the operators that are given no action, by body and by what is beside them.
    known: HashMap<(*const Node, Beside), Steps>,
    /// Those being looked at, and which of them were met again inside (`RECURSIVE`).
    open: HashSet<(*const Node, Beside)>,
    again: HashSet<(*const Node, Beside)>,
    depth: usize,
    left: usize,
}

impl<'a> Walk<'a> {
    fn new(names: &'a ActionNames<'a>) -> Self {
        Self {
            names,
            ev: names.model.ev,
            uses: BTreeMap::new(),
            known: HashMap::new(),
            open: HashSet::new(),
            again: HashSet::new(),
            depth: 0,
            left: MAX_STEPS,
        }
    }

    fn over(names: &'a ActionNames<'a>, e: N, ctx: &C) -> Self {
        let mut walk = Self::new(names);
        walk.steps(e, ctx, Beside::Nothing);
        walk
    }

    /// What the action `e` may do. Conditions on the current state, `\E` and `LET` do not count.
    ///
    /// `beside` something else, what an `IF` chooses or a condition guards may be a helper too.
    fn steps(&mut self, e: N, ctx: &C, beside: Beside) -> Steps {
        if !self.is_action(e, ctx, &mut MAX_DEPTH.clone()) {
            return Steps::default();
        }
        let mut each = |items: Vec<N>| -> Vec<Steps> {
            let items = items.into_iter();
            let items = items.filter(|e| self.is_action(e, ctx, &mut MAX_DEPTH.clone()));
            let items: Vec<N> = items.collect();
            let steps = items.into_iter().map(|e| self.steps(e, ctx, beside));
            steps.collect()
        };
        // Parts of one step: it is a group only if one of them is.
        let any_group = |parts: Vec<Steps>| -> Option<Steps> {
            let groups: Vec<Steps> = parts.into_iter().filter(|s| s.group).collect();
            (!groups.is_empty()).then(|| Steps::cases(groups))
        };
        let in_place = |names: &ActionNames| Steps::unnamed(names.place(e));
        match &e.e {
            E::Let { defs, body } => self.steps(body, &self.ev.bind_let(defs, ctx), beside),
            E::Lambda { body, .. } => self.steps(body, ctx, beside),
            E::Quant {
                forall,
                bounds,
                body,
            } => {
                let ctx = bind_names(bounds, ctx);
                let beside = if *forall { Beside::Changes } else { beside };
                let steps = self.steps(body, &ctx, beside);
                if *forall && !steps.group {
                    return in_place(self.names);
                }
                steps
            }
            E::Op(K::Or, items) => Steps::choice(each(items.iter().collect()), beside),
            E::Op(K::If, _) | E::Case { .. } => {
                let cases: Vec<N> = match &e.e {
                    E::Op(_, items) => items[1..].iter().collect(),
                    E::Case { arms, other } => {
                        let arms = arms.iter().map(|(_, e)| e);
                        arms.chain(other.as_deref()).collect()
                    }
                    _ => Vec::new(),
                };
                let cases = each(cases);
                if beside == Beside::Nothing {
                    return Steps::cases(cases);
                }
                any_group(cases).unwrap_or_else(|| in_place(self.names))
            }
            E::Op(K::And, items) => {
                let parts = items.iter();
                let parts = parts.filter(|e| self.is_action(e, ctx, &mut MAX_DEPTH.clone()));
                let parts: Vec<N> = parts.collect();
                if let [only] = parts[..] {
                    let mut steps = self.steps(only, ctx, beside);
                    steps.bare &= beside != Beside::Changes;
                    return steps;
                }
                // With one part that is not `UNCHANGED`, that part is what the step does.
                let changes = parts.iter().filter(|e| !e.is_k(K::Unchanged)).count();
                let beside = match beside {
                    Beside::Changes => Beside::Changes,
                    _ if changes > 1 => Beside::Changes,
                    _ => Beside::Unchanged,
                };
                let parts = parts.into_iter().map(|e| self.steps(e, ctx, beside));
                any_group(parts.collect()).unwrap_or_else(|| in_place(self.names))
            }
            E::App { .. } => match self.ev.expand_app(e, ctx) {
                Ok(Some((body, inner))) => match self.operator(e, ctx) {
                    Some(name) => self.applied(&name, body, &inner, beside),
                    None => self.steps(body, &inner, beside),
                },
                _ => in_place(self.names),
            },
            _ => in_place(self.names),
        }
    }

    /// The steps of the operator `name`, whose own name stands for them unless it is a group or
    /// only wraps another operator.
    fn applied(&mut self, name: &str, body: N, ctx: &C, beside: Beside) -> Steps {
        let takes_action = self.takes_action(ctx);
        let uses = self.uses.entry(name.to_string()).or_default();
        if takes_action || !uses.iter().any(|(b, _)| std::ptr::eq(*b, body)) {
            uses.push((body, ctx.clone()));
        }
        let key = (body as *const Node, beside);
        if !takes_action {
            if let Some(steps) = self.known.get(&key) {
                return steps.clone();
            }
            if !self.open.insert(key) {
                self.again.insert(key);
                return Steps::default();
            }
        }
        if self.depth == MAX_DEPTH || self.left == 0 {
            let group = true;
            return Steps {
                group,
                ..Steps::unnamed(self.names.place(body))
            };
        }
        self.depth += 1;
        self.left -= 1;
        let mut steps = self.steps(body, ctx, beside);
        self.depth -= 1;
        let declared = |name: &str| self.names.declared.iter().any(|d| d == name);
        if steps.only().is_some() {
            for inner in steps.named.values_mut() {
                if declared(name) && !declared(inner) {
                    *inner = name.to_string();
                }
            }
            steps.bare = true;
        } else if !steps.group && !steps.unnamed.is_empty() {
            steps = Steps {
                named: BTreeMap::from([(body as *const Node, name.to_string())]),
                bare: true,
                ..Steps::default()
            };
        }
        if !takes_action {
            self.open.remove(&key);
            self.again.remove(&key);
            // Inside a cycle that is still open, some of the alternatives are missing.
            if self.again.is_empty() {
                self.known.insert(key, steps.clone());
            }
        }
        steps
    }

    /// The name of the operator that `e` applies. None: a parameter that stands for an expression.
    fn operator(&self, e: N, ctx: &C) -> Option<String> {
        let E::App { name, r, .. } = &e.e else {
            return None;
        };
        let value = match r.get() {
            Res::Local if self.ev.let_def(ctx, *name).is_some() => return Some(text(*name)),
            Res::Local => self.ev.lookup_value(ctx, *name, None).ok(),
            Res::Decl(_) => self.ev.env_lookup(&base_of(ctx), *name),
            _ => None,
        };
        match value {
            Some(Value::DefRef(d)) => Some(text(d.def.name)),
            Some(_) => None,
            None => Some(text(*name)),
        }
    }

    /// Whether `e` says something about the next state. `ENABLED A` does not. `left` bounds how
    /// many operators are looked into; past it, the answer is yes.
    fn is_action(&self, e: N, ctx: &C, left: &mut usize) -> bool {
        match &e.e {
            E::Op(K::Enabled, _) => false,
            E::Op(K::Prime | K::Unchanged | K::BoxAct | K::AngleAct | K::Cdot, _) => true,
            E::Let { defs, body } => self.is_action(body, &self.ev.bind_let(defs, ctx), left),
            E::Quant { bounds, body, .. } => self.is_action(body, &bind_names(bounds, ctx), left),
            E::App { args, r, .. } => {
                let by_itself = match r.get() {
                    Res::Def(d) => def_level(d) >= 2,
                    Res::Decl(d) => !d.is_var,
                    _ => true,
                };
                if !by_itself && !args.iter().any(|a| self.is_action(a, ctx, left)) {
                    return false;
                }
                if *left == 0 {
                    return true;
                }
                *left -= 1;
                match self.ev.expand_app(e, ctx) {
                    Ok(Some((body, inner))) => self.is_action(body, &inner, left),
                    _ => level_of(e) >= 2,
                }
            }
            _ => {
                let mut found = false;
                for_children(e, &mut |c| found = found || self.is_action(c, ctx, left));
                found
            }
        }
    }

    /// Whether an operator with the parameters in `ctx` was given an action.
    fn takes_action(&self, ctx: &C) -> bool {
        let (mut at, base) = (ctx.clone(), base_of(ctx));
        let mut in_base = false;
        loop {
            while let Some(node) = at {
                let found = match &node.val {
                    Bind::Val(Value::Thunk(t)) => {
                        self.is_action(t.e, &t.ctx, &mut MAX_DEPTH.clone())
                    }
                    Bind::Val(Value::DefRef(d)) => def_level(d.def) >= 2,
                    Bind::Val(Value::Closure(c)) => {
                        self.is_action(c.body, &c.ctx, &mut MAX_DEPTH.clone())
                    }
                    _ => false,
                };
                if found {
                    return true;
                }
                at = node.next.clone();
            }
            if in_base {
                return false;
            }
            in_base = true;
            at = base.clone();
        }
    }
}

/// The names that a quantifier binds are there, but have no value.
fn bind_names(bounds: &'static [Bound], ctx: &C) -> C {
    let names = bounds.iter().flat_map(|b| [&b.names, &b.tuple]);
    let names = names.flatten().flatten();
    names.fold(ctx.clone(), |ctx, name| cons(*name, Value::Undef, &ctx))
}

fn text(name: Name) -> String {
    name_str(name).to_string()
}
