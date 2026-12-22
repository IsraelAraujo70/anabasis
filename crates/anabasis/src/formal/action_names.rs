//! What the name of an action stands for.
//!
//! The checker names a step after the innermost operator it could take apart. A step it could not
//! take apart, or one written in place among named ones, gets the name of the group it is in.
//! Listing that name in `hidden_actions` would let everything in the group go unobserved, so a name
//! is accepted only when it stands for one action (see "Unobserved steps" in `docs/contract.md`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use everystate::ast::{E, K, LetDef, N, Node, Param, Res};
use everystate::eval::C;
use everystate::intern::{Name, name_str};
use everystate::model::{Action, Model, expr_level};
use everystate::modules::{for_children, level_of};

use super::conformance::collect_declared_actions;

/// How many names a message lists.
const MAX_LISTED: usize = 12;

/// How deep operators that take an action as an argument are followed, and how many uses are kept.
const MAX_DEPTH: usize = 50;

/// What the parameters and the `LET` operators around an expression are.
type Env = Option<Rc<Bind>>;

struct Bind {
    name: Name,
    to: Bound,
    next: Env,
}

#[derive(Clone)]
enum Bound {
    /// The argument given to a parameter, with what surrounds it where it is written.
    Arg(N, Env),
    /// An operator of a `LET`: its parameters and its body.
    Let(&'static [Param], N),
}

/// An operator, as applied somewhere.
#[derive(Clone)]
struct Op {
    name: Name,
    body: N,
    env: Env,
}

enum Applied {
    Op(Op),
    /// A parameter: what was given for it.
    Arg(N, Env),
}

/// One of the alternatives of an action, guards aside.
enum Step {
    /// All of it is the step of another operator.
    Op(Op),
    /// Written in place, without a name of its own.
    Unnamed(N),
}

impl Step {
    /// Equal for the steps of one operator, and for the unnamed ones, which are of the operator
    /// they are written in.
    fn key(&self) -> Option<*const Node> {
        match self {
            Step::Op(op) => Some(op.body),
            Step::Unnamed(_) => None,
        }
    }
}

/// Whether `steps` offer the step of a named operator or something else.
fn is_choice(steps: &[Step]) -> bool {
    steps.iter().any(|step| step.key() != steps[0].key())
}

/// The operators that the next-state relation offers as steps, by name.
pub(super) struct ActionNames<'a> {
    model: &'a Model,
    declared: Vec<String>,
    /// The `LET`s around the next-state relation.
    ctx: C,
    uses: BTreeMap<String, Vec<Op>>,
}

impl<'a> ActionNames<'a> {
    pub(super) fn of(model: &'a Model) -> Self {
        let mut names = Self {
            model,
            declared: collect_declared_actions(model),
            ctx: None,
            uses: BTreeMap::new(),
        };
        if let Some((next, ctx)) = &model.next {
            names.ctx = ctx.clone();
            let steps = names.steps_of(next, &None);
            names.collect(steps, 0);
        }
        names
    }

    fn collect(&mut self, steps: Vec<Step>, depth: usize) {
        for step in steps {
            let Step::Op(op) = step else { continue };
            // An operator that is given an action does something else in each use.
            let takes_action = self.has_action_argument(&op.env);
            let uses = self.uses.entry(name_str(op.name).to_string());
            let uses = uses.or_default();
            let known = uses.iter().any(|u| std::ptr::eq(u.body, op.body));
            if known && (!takes_action || depth > MAX_DEPTH || uses.len() > MAX_DEPTH) {
                continue;
            }
            uses.push(op.clone());
            let inner = self.steps_of(op.body, &op.env);
            self.collect(inner, depth + 1);
        }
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

    /// What `name` groups, if it does not stand for one action.
    fn group(&self, name: &str) -> Option<String> {
        let uses = self.uses.get(name)?;
        let mut places: Vec<String> = uses.iter().map(|op| self.place(op.body)).collect();
        places.sort();
        places.dedup();
        if uses.iter().any(|op| !std::ptr::eq(op.body, uses[0].body)) {
            let places = places.join(", ");
            return Some(format!(
                "'{name}' is the name of different operators ({places})"
            ));
        }
        let (mut names, mut unnamed) = (BTreeSet::new(), BTreeSet::new());
        let mut seen = HashSet::new();
        if !self.contents(uses.clone(), &mut seen, &mut names, &mut unnamed) {
            return None;
        }
        let mut parts: Vec<String> = names.into_iter().collect();
        if parts.len() > MAX_LISTED {
            let more = parts.len() - MAX_LISTED;
            parts.truncate(MAX_LISTED);
            parts.push(format!("{more} more"));
        }
        if !unnamed.is_empty() {
            let unnamed: Vec<String> = unnamed.into_iter().collect();
            parts.push(format!("steps without a name ({})", unnamed.join(", ")));
        }
        Some(format!("'{name}' groups actions: {}", parts.join(", ")))
    }

    /// Adds what `ops`, uses of one operator, offer. Returns whether that is a choice between the
    /// step of a named operator and something else. An operator that only wraps another one, with a
    /// guard or an `\E`, is not a choice; what the other one offers may be.
    fn contents(
        &self,
        mut ops: Vec<Op>,
        seen: &mut HashSet<*const Node>,
        names: &mut BTreeSet<String>,
        unnamed: &mut BTreeSet<String>,
    ) -> bool {
        loop {
            seen.extend(ops.iter().map(|op| op.body as *const Node));
            let steps = ops.iter().flat_map(|op| self.steps_of(op.body, &op.env));
            // A recursive operator is not one of its own alternatives.
            let steps: Vec<Step> = steps
                .filter(|step| step.key().is_none_or(|key| !seen.contains(&key)))
                .collect();
            if is_choice(&steps) {
                for step in steps {
                    match step {
                        Step::Unnamed(e) => {
                            unnamed.insert(self.place(e));
                        }
                        Step::Op(op) => {
                            let name = name_str(op.name).to_string();
                            if !self.contents(vec![op.clone()], &mut seen.clone(), names, unnamed) {
                                names.insert(self.called(op).unwrap_or(name));
                            }
                        }
                    }
                }
                return true;
            }
            ops = steps
                .into_iter()
                .filter_map(|step| match step {
                    Step::Op(op) => Some(op),
                    Step::Unnamed(_) => None,
                })
                .collect();
            if ops.is_empty() {
                return false;
            }
        }
    }

    /// The action of the model that the steps of `op` are, when `op` is not a choice.
    fn called(&self, mut op: Op) -> Option<String> {
        for _ in 0..MAX_DEPTH {
            let name = name_str(op.name).to_string();
            if self.declared.contains(&name) {
                return Some(name);
            }
            match self.steps_of(op.body, &op.env).into_iter().next() {
                Some(Step::Op(inner)) => op = inner,
                _ => break,
            }
        }
        None
    }

    /// How to give a name to what is in the group `name` and does not have one.
    fn lost_in_group(&self, name: &str) -> String {
        let (mut names, mut unnamed) = (BTreeSet::new(), BTreeSet::new());
        let uses = self.uses.get(name).cloned().unwrap_or_default();
        self.contents(uses, &mut HashSet::new(), &mut names, &mut unnamed);
        let mut out = String::new();
        if !unnamed.is_empty() {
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
        if let Some(op) = self.uses.get(name).and_then(|uses| uses.first())
            && let Some(called) = self.called(op.clone())
        {
            return Some(format!(
                "'{name}' is not an action of {}: the steps of '{name}' are called '{called}'.",
                self.model.root_name
            ));
        }
        let actions = self.model.actions.iter();
        let holders: Vec<&Action> = actions
            .filter(|a| self.reaches(a.e, &None, name, &mut HashSet::new()))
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

    /// Whether the action `e` applies the operator `name`, itself or through another one.
    fn reaches(&self, e: N, env: &Env, name: &str, seen: &mut HashSet<*const Node>) -> bool {
        if !self.is_action(e, env) {
            return false;
        }
        if let E::App { name: applied, .. } = &e.e {
            if &*name_str(*applied) == name {
                return true;
            }
            let found = match self.apply(e, env) {
                Some(Applied::Op(op)) => {
                    seen.insert(op.body) && self.reaches(op.body, &op.env, name, seen)
                }
                Some(Applied::Arg(e, env)) => seen.insert(e) && self.reaches(e, &env, name, seen),
                None => false,
            };
            if found {
                return true;
            }
        }
        let env = match &e.e {
            E::Let { defs, .. } => bind_let(defs, env),
            _ => env.clone(),
        };
        let mut found = false;
        for_children(e, &mut |c| {
            found = found || self.reaches(c, &env, name, seen);
        });
        found
    }

    /// The alternatives of the action `e`, with the guards left out.
    fn steps_of(&self, e: N, env: &Env) -> Vec<Step> {
        self.alternatives(e, env, true)
    }

    /// `whole`: `e` is all of the step. Otherwise other changes are written next to it, and an
    /// operator under a guard or an `IF` is a helper that says how some of the variables change.
    /// One that is itself an alternative of a `\/` is an action all the same.
    fn alternatives(&self, e: N, env: &Env, whole: bool) -> Vec<Step> {
        let all = |items: Vec<N>| -> Vec<Step> {
            let steps = items.iter().map(|e| self.alternatives(e, env, whole));
            steps.flatten().collect()
        };
        // One action may leave one of its cases to an operator. Two of them are two actions.
        let cases = |items: Vec<N>| -> Vec<Step> {
            let cases = items.iter().map(|e| self.alternatives(e, env, whole));
            let cases: Vec<Vec<Step>> = cases.collect();
            let inner = cases.iter().any(|steps| is_choice(steps));
            let steps: Vec<Step> = cases.into_iter().flatten().collect();
            let named: HashSet<_> = steps.iter().filter_map(Step::key).collect();
            if !inner && named.len() < 2 && is_choice(&steps) {
                vec![Step::Unnamed(e)]
            } else {
                steps
            }
        };
        if !self.is_action(e, env) {
            return Vec::new();
        }
        match &e.e {
            E::Let { defs, body } => self.alternatives(body, &bind_let(defs, env), whole),
            E::Lambda { body, .. } => self.alternatives(body, env, whole),
            E::Quant {
                forall: false,
                body,
                ..
            } => self.alternatives(body, env, whole),
            E::Op(K::Or, items) => all(items.iter().collect()),
            E::Op(K::If, items) if whole => cases(vec![&items[1], &items[2]]),
            E::Case { arms, other } if whole => {
                let arms = arms.iter().map(|(_, e)| e);
                cases(arms.chain(other.as_deref()).collect())
            }
            E::Op(K::And, items) => {
                let parts = items.iter().filter(|e| self.is_action(e, env));
                let parts: Vec<N> = parts.collect();
                if let ([only], true) = (&parts[..], whole) {
                    return self.alternatives(only, env, true);
                }
                let choices = parts.iter().flat_map(|e| self.choice_beside(e, env));
                let choices: Vec<Step> = choices.collect();
                if choices.is_empty() {
                    vec![Step::Unnamed(e)]
                } else {
                    choices
                }
            }
            E::App { .. } => match self.apply(e, env) {
                Some(Applied::Op(op)) => vec![Step::Op(op)],
                Some(Applied::Arg(e, env)) => self.alternatives(e, &env, whole),
                None => vec![Step::Unnamed(e)],
            },
            _ => vec![Step::Unnamed(e)],
        }
    }

    /// The alternatives of `e`, which has other changes next to it, if they are a choice of actions.
    /// The choice may be written in the operator that `e` applies.
    fn choice_beside(&self, e: N, env: &Env) -> Vec<Step> {
        let mut steps = self.alternatives(e, env, false);
        for _ in 0..MAX_DEPTH {
            if is_choice(&steps) {
                return steps;
            }
            let Some(Step::Op(op)) = steps.first() else {
                break;
            };
            steps = self.alternatives(op.body, &op.env, false);
        }
        Vec::new()
    }

    /// What the application `e` stands for. None: a builtin operator, a variable or a bound value.
    fn apply(&self, e: N, env: &Env) -> Option<Applied> {
        let E::App { name, args, r, .. } = &e.e else {
            return None;
        };
        let (params, body, base): (&'static [Param], N, Env) = match r.get() {
            Res::Local => match self.bound(*name, env)? {
                (Bound::Arg(e, env), _) => return Some(Applied::Arg(e, env)),
                (Bound::Let(params, body), at) => (params, body, at),
            },
            Res::None => return None,
            Res::Def(_) | Res::Decl(_) => {
                let mut def = match r.get() {
                    Res::Decl(decl) => decl.subst.get()?,
                    Res::Def(def) => def,
                    _ => return None,
                }
                .resolved();
                while let Some(inst) = &def.inst {
                    def = inst.orig;
                }
                (&def.params, def.body.get()?, None)
            }
        };
        // The parameters of an instance come before those of its operator.
        let args = &args[args.len().saturating_sub(params.len())..];
        let env = params.iter().zip(args).fold(base, |next, (param, arg)| {
            let to = match (&arg.e, self.apply(arg, env)) {
                (E::App { args, .. }, Some(Applied::Arg(e, env))) if args.is_empty() => {
                    Bound::Arg(e, env)
                }
                _ => Bound::Arg(arg, env.clone()),
            };
            let name = param.name;
            Some(Rc::new(Bind { name, to, next }))
        });
        let name = *name;
        Some(Applied::Op(Op { name, body, env }))
    }

    /// What the local `name` is, and the scope in which its body is read.
    fn bound(&self, name: Name, env: &Env) -> Option<(Bound, Env)> {
        let mut at = env;
        while let Some(bind) = at {
            if bind.name == name {
                return Some((bind.to.clone(), at.clone()));
            }
            at = &bind.next;
        }
        let def = self.model.ev.let_def(&self.ctx, name)?;
        Some((Bound::Let(&def.params, &def.body), None))
    }

    /// Whether `e` says something about the next state, also through its parameters.
    fn is_action(&self, e: N, env: &Env) -> bool {
        fn go(names: &ActionNames, e: N, env: &Env, seen: &mut HashSet<*const Node>) -> bool {
            if level_of(e) >= 2 {
                return true;
            }
            if let E::App { name, r, .. } = &e.e
                && matches!(r.get(), Res::Local)
            {
                let found = match names.bound(*name, env) {
                    Some((Bound::Arg(e, env), _)) => seen.insert(e) && go(names, e, &env, seen),
                    Some((Bound::Let(_, e), at)) => seen.insert(e) && go(names, e, &at, seen),
                    // An operator of an INSTANCE in a LET, which is not followed.
                    None => name_str(*name).contains('!'),
                };
                if found {
                    return true;
                }
            }
            if e.is_k(K::Enabled) {
                return false;
            }
            let mut found = false;
            for_children(e, &mut |c| found = found || go(names, c, env, seen));
            found
        }
        go(self, e, env, &mut HashSet::new())
    }

    fn has_action_argument(&self, env: &Env) -> bool {
        let mut at = env;
        while let Some(bind) = at {
            if let Bound::Arg(e, env) = &bind.to
                && self.is_action(e, env)
            {
                return true;
            }
            at = &bind.next;
        }
        false
    }

    fn place(&self, e: N) -> String {
        let line = e.loc[0];
        match e.module_str() {
            Some(module) if module != self.model.root_name => format!("line {line} of {module}"),
            _ => format!("line {line}"),
        }
    }
}

fn bind_let(defs: &'static [LetDef], env: &Env) -> Env {
    defs.iter().fold(env.clone(), |next, def| match def {
        LetDef::Def(def) => {
            let (name, to) = (def.name, Bound::Let(&def.params, &def.body));
            Some(Rc::new(Bind { name, to, next }))
        }
        LetDef::Inst(_) => next,
    })
}
