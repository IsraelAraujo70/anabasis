//! Builds a checkable model from a root module and a configuration (port of model.ts).
use crate::ast::*;
use crate::cfg::Config;
use crate::eval::*;
use crate::intern::*;
use crate::modules::*;
use crate::stdlib::{apply_overrides, build_stdlib, global_defs};
use crate::value::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

pub struct Pred {
    pub name: String,
    pub e: N,
    pub ctx: C,
}
pub struct Action {
    pub name: String,
    pub params: String,
    /// The parameters of the action's definition and their values (same order as `params`).
    pub param_vals: Vec<(String, Value)>,
    pub loc: Loc,
    pub module: String,
    pub e: N,
    pub ctx: C,
    pub cover: Cover,
    /// What this part of the next-state relation is by itself, where the fields above are those of
    /// something TLC does not take apart (`Builder::hold`).
    pub part: Option<Box<Part>>,
}
/// An action's own name, parameters with their values, and position.
pub struct Part {
    pub name: String,
    pub params: String,
    pub param_vals: Vec<(String, Value)>,
    pub loc: Loc,
    pub module: String,
}
impl Action {
    /// What `conform` knows the action by: its own name and parameters, also inside something that is
    /// one action to TLC.
    pub fn part_name(&self) -> &str {
        self.part.as_ref().map_or(&self.name, |p| &p.name)
    }
    pub fn part_params(&self) -> &str {
        self.part.as_ref().map_or(&self.params, |p| &p.params)
    }
    pub fn part_vals(&self) -> &[(String, Value)] {
        self.part.as_ref().map_or(&self.param_vals, |p| &p.param_vals)
    }
    /// The parameters as TLC's record of the action has them (its context, by name): of two with one
    /// name, a parameter of an instance and one of its operator, the first.
    pub fn context(&self) -> Vec<&(String, Value)> {
        let mut out: Vec<&(String, Value)> = vec![];
        for p in &self.param_vals {
            if !out.iter().any(|q| q.0 == p.0) {
                out.push(p);
            }
        }
        out
    }
    /// The line of a behaviour for a step by the action alone (`conform -behavior`).
    pub fn part_label(&self) -> String {
        let (loc, module) = self.part.as_ref().map_or((&self.loc, &self.module), |p| (&p.loc, &p.module));
        format!("<{}{} line {}, col {} to line {}, col {} of module {}>", self.part_name(), self.part_params(), loc[0], loc[1], loc[2], loc[3], module)
    }
}
/// What TLC's coverage report (`-coverage`) knows an action or an initial predicate by. TLC does not
/// always cut the next-state relation where `split` does: an operator of an instance with substitutions
/// is one action to it. (Nothing here is allocated: a check without `-coverage` pays for no labels.)
#[derive(Clone, Copy)]
pub struct Cover {
    /// the definition it is in: its name, its left-hand side and its module; None: in no definition
    pub def: Option<(Name, Loc, Name)>,
    /// where TLC's action is written (module, position): the report is in this order
    pub at: (Name, Loc),
    /// whether it is all of the definition, not a part of it
    pub whole: bool,
    /// the line of TLC's report: actions with the same key are counted together
    pub key: usize,
    /// whether it is a part of something TLC does not take apart: those with the same key are one
    /// action to TLC
    pub held: bool,
}
impl Cover {
    /// `<Name line ... of module M>`: the name and left-hand side of the definition, then, for a part
    /// of the definition, where the part is, in parentheses. Without a definition, `<Action ...>` and
    /// where it is written.
    pub fn label(&self) -> String {
        let (m, at) = (name_str(self.at.0), self.at.1);
        match self.def {
            None => format!("<Action {}>", loc_str(&at, &m)),
            Some((n, h, hm)) if self.whole => format!("<{} {}>", n, loc_str(&h, &name_str(hm))),
            Some((n, h, hm)) => format!("<{} {} ({} {} {} {})>", n, loc_str(&h, &name_str(hm)), at[0], at[1], at[2], at[3]),
        }
    }
}
/// The definition TLC has an action in, while `split` goes down the next-state relation.
#[derive(Clone, Copy, Default)]
struct InDef {
    /// its name, its left-hand side and its module; None outside any definition (`[][x' = 1]_x`)
    def: Option<(Name, Loc, Name)>,
    body: Option<(Name, Loc)>,
    /// what TLC does not take apart (an instance with substitutions, a conjunction with one item): its
    /// key and where it is
    held: Option<(usize, Loc, Name)>,
}
impl InDef {
    /// Inside `d`. (What TLC does not take apart stays one action of the definition it is in.)
    fn of(d: &'static Def, within: &InDef) -> InDef {
        if within.held.is_some() {
            return *within;
        }
        let m = d.module;
        let held = d.inst.as_ref().filter(|i| !i.substs.is_empty()).map(|i| (d as *const Def as usize, i.loc, m));
        let body = match &d.inst {
            Some(i) => Some((m, i.loc)),
            None => d.body.get().map(|b| (m, b.loc)),
        };
        InDef { def: Some((d.name, d.head, m)), body, held }
    }
    /// Past what stands in front of `e`. TLC goes through a label and the bullet of a disjunction with one
    /// item, and what follows is then a part of the definition; a conjunction with one item is one action
    /// to it, bullet included.
    fn through(&self, e: N, module: &str) -> InDef {
        let mut w = *self;
        if w.held.is_some() || e.wraps.is_empty() {
            return w;
        }
        let m = name(module);
        let mut whole = w.body == Some((m, e.loc));
        w.body = None;
        for x in &e.wraps {
            if let Wrap::Bullet(false, loc) = x {
                let loc = *loc;
                w.held = Some((e as *const Node as usize, loc, m));
                if whole {
                    w.body = Some((m, loc));
                }
                break;
            }
            whole = false;
        }
        w
    }
    fn cover(&self, e: N, module: &str) -> Cover {
        let (key, at) = match self.held {
            Some((k, loc, m)) => (k, (m, loc)),
            None => (e as *const Node as usize, (name(module), e.loc)),
        };
        Cover { def: self.def, at, whole: self.body == Some(at), key, held: self.held.is_some() }
    }
}
pub struct PostCond {
    pub possible: bool,
    pub pred: Pred,
    pub loc: Loc,
    pub module: String,
}
pub struct Model {
    /// A numeral of the specification that TLC cannot handle: the model is not to be checked
    /// (`build_model` fails with it; the command line says it where TLC does, after "Starting...").
    pub refused: Option<TlaError>,
    pub root_name: String,
    pub root: Rc<ModuleInfo>,
    pub loader: Loader,
    pub ev: &'static Evaluator,
    pub vars: Vec<&'static Decl>,
    pub inits: Vec<Pred>,
    /// what TLC's coverage report calls each of `inits`
    pub init_labels: Vec<Cover>,
    pub actions: Vec<Action>,
    // anabasis: the name of the steps of Next that are not an operator of their own (see `split`).
    pub next_name: String,
    // anabasis: the next-state relation before `split` takes it apart.
    pub next: Option<(N, C)>,
    pub invariants: Vec<Pred>,
    pub implied_inits: Vec<Pred>,
    pub implied_actions: Vec<Pred>,
    pub constraints: Vec<Pred>,
    pub action_constraints: Vec<Pred>,
    pub fairness: Vec<Pred>,
    pub live_props: Vec<Pred>,
    pub symmetry: Option<Vec<HashMap<StrId, StrId>>>,
    pub view: Option<Pred>,
    pub alias: Option<Pred>,
    pub postconditions: Vec<PostCond>,
    pub check_deadlock: bool,
}

/// The standard modules TLC loads whatever the specification extends.
const ALWAYS_LOADED: [&str; 6] = ["Naturals", "Integers", "Sequences", "FiniteSets", "TLC", "TLCExt"];

fn config_err<T>(msg: String) -> R<T> {
    err("config", msg)
}

pub fn loc_str(loc: &Loc, module: &str) -> String {
    format!("line {}, col {} to line {}, col {} of module {}", loc[0], loc[1], loc[2], loc[3], module)
}

pub(crate) fn body_loc(d: Sym) -> (Loc, String) {
    match d {
        Sym::Def(dd) => {
            let mut o = dd.resolved();
            while let Some(inst) = &o.inst {
                o = inst.orig;
            }
            match o.body.get() {
                Some(bd) => (bd.loc, bd.module.get().unwrap_or(o.module).to_string()),
                None => (o.loc, o.module.to_string()),
            }
        }
        Sym::Decl(dd) => ([0; 4], dd.module.to_string()),
    }
}

fn mk_app(nm: &str, sym: Sym) -> N {
    let (loc, r) = match sym {
        Sym::Def(d) => (d.loc, Res::Def(d)),
        Sym::Decl(d) => ([0; 4], Res::Decl(d)),
    };
    leak(Node::new(loc, E::App { name: name(nm), args: vec![], sel: None, r: Cell::new(r) }))
}

struct Builder {
    ev: &'static Evaluator,
    inits: Vec<Pred>,
    init_labels: Vec<Cover>,
    actions: Vec<Action>,
    invariants: Vec<Pred>,
    implied_inits: Vec<Pred>,
    implied_actions: Vec<Pred>,
    fairness: Vec<Pred>,
    live_props: Vec<Pred>,
    /// the PROPERTY entry being taken apart: what TLC calls each of its temporal parts
    prop: String,
    next_pred: Option<(N, C, String)>,
    next_subs: Subs,
    /// what `tlc_value` found for each definition
    consts: HashMap<usize, Option<Value>>,
}

/// Is `n` constant to TLC's Spec.getLevelBound: no variable, prime, ENABLED or temporal operator in it or in
/// the definitions it reaches? (Each definition is followed once. The levels cached on the nodes are not
/// used: computed from inside a recursive definition, they can be too low for its recursive calls.)
fn constant_bound(n: N, seen: &mut HashSet<usize>) -> bool {
    match &n.e {
        E::Op(K::Prime | K::Unchanged | K::BoxAct | K::AngleAct | K::Cdot | K::Enabled | K::Always | K::Eventually | K::LeadsTo | K::Guarantee | K::Wf | K::Sf, _) | E::TQuant { .. } => return false,
        E::App { r, .. } => {
            let d = match r.get() {
                Res::Decl(d) if d.is_var => return false,
                Res::Decl(d) => d.subst.get(),
                Res::Def(d) => Some(d),
                _ => None,
            };
            if let Some(d) = d.map(|d| d.over.get().unwrap_or(d)) {
                if d.inst.is_some() {
                    if def_level(d) > 0 {
                        return false;
                    }
                } else if seen.insert(d as *const Def as usize) && d.body.get().is_some_and(|b| !constant_bound(b, seen)) {
                    return false;
                }
            }
        }
        _ => {}
    }
    let mut ok = true;
    for_children(n, &mut |c| ok = ok && constant_bound(c, seen));
    ok
}

fn is_tla(e: &Fail) -> bool {
    matches!(e, Fail::Tla(_))
}

/// An initial predicate in no definition, to TLC's coverage report: where it is written, or the instance
/// statement the specification came through (`subs`).
fn unnamed(e: N, subs: &Subs) -> Cover {
    let at = match subs {
        Some((loc, m)) => (*m, *loc),
        None => (e.module.get().unwrap_or_else(|| name("")), e.loc),
    };
    Cover { def: None, at, whole: false, key: 0, held: false }
}
/// The outermost instance with substitutions that the specification is an operator of: TLC keeps what
/// is inside under the INSTANCE statement (its position, the module it is in).
type Subs = Option<(Loc, Name)>;

fn app_parts(e: N) -> Option<(Name, &'static [Node], Res)> {
    match &e.e {
        E::App { name, args, r, .. } => Some((*name, &args[..], r.get())),
        _ => None,
    }
}

impl Builder {
    fn lvl(&self, e: N, ctx: &C) -> i8 {
        expr_level(self.ev, e, ctx)
    }

    fn process_spec(&mut self, e: N, ctx: &C, nm: &str, subs: &Subs) -> R<()> {
        let ev = self.ev;
        match &e.e {
            E::Let { defs, body } => return self.process_spec(body, &ev.bind_let(defs, ctx), nm, subs),
            E::App { .. } => {
                if let Some((b, c)) = ev.expand_app(e, ctx)? {
                    let (an, args, r) = app_parts(e).unwrap();
                    let nm2 = if args.is_empty() && !matches!(r, Res::Local) { an.to_string() } else { nm.to_string() };
                    if self.lvl(b, &c) <= 1 {
                        self.init_labels.push(match (r, subs) {
                            (Res::Def(d), None) if args.is_empty() => Cover { def: Some((an, d.head, d.module)), at: (d.module, d.loc), whole: true, key: 0, held: false },
                            (Res::Def(d), Some((at, m))) if args.is_empty() => Cover { def: Some((an, d.head, d.module)), at: (*m, *at), whole: false, key: 0, held: false },
                            _ => unnamed(e, subs),
                        });
                        self.inits.push(Pred { name: nm2, e: b, ctx: c });
                        return Ok(());
                    }
                    let inst = match r {
                        Res::Def(d) => d.resolved().inst.as_ref().filter(|i| !i.substs.is_empty()).map(|i| (i.loc, d.resolved().module)),
                        _ => None,
                    };
                    return self.process_spec(b, &c, &nm2, &subs.clone().or(inst));
                }
            }
            E::Op(K::And, a) => {
                for c in a {
                    self.process_spec(c, ctx, nm, subs)?;
                }
                return Ok(());
            }
            E::Op(K::Always, a) => {
                let arg = &a[0];
                if let E::Op(K::BoxAct, ba) = &arg.e {
                    if self.next_pred.is_some() {
                        return config_err("TLC cannot handle a specification with more than one next-state relation ([][Next]_v conjunct).".into());
                    }
                    self.next_pred = Some((&ba[0], ctx.clone(), String::new()));
                    self.next_subs = subs.clone();
                    return Ok(());
                }
                if self.lvl(arg, ctx) <= 1 {
                    return config_err(format!(
                        "TLC cannot handle the temporal formula {}: a []P conjunct with a state predicate P in a specification is not supported (use an INVARIANT instead).",
                        nm
                    ));
                }
                self.fairness.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
                return Ok(());
            }
            _ => {}
        }
        let l = self.lvl(e, ctx);
        if l <= 1 {
            self.init_labels.push(unnamed(e, subs));
            self.inits.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
        } else if l == 3 {
            self.fairness.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
        } else {
            return config_err("TLC cannot handle a conjunct of the specification that is an action formula outside [][...]_v.".into());
        }
        Ok(())
    }

    fn param_str(&self, params: &[Param], ctx: &C) -> (String, Vec<(String, Value)>) {
        if params.is_empty() {
            return (String::new(), vec![]);
        }
        let mut vals = vec![];
        let mut pairs = vec![];
        for p in params {
            let v = self.ev.lookup_value(ctx, p.name, None).and_then(|b| self.ev.unthunk(&b));
            vals.push(v.as_ref().map(fmt).unwrap_or_else(|_| "?".to_string()));
            pairs.push((p.name.to_string(), v.unwrap_or(Value::Undef)));
        }
        (format!("({})", vals.join(",")), pairs)
    }

    /// What TLC does not take apart (`InDef::held`) is one action to it: an operator of an instance with
    /// substitutions, named after the operator and located at the INSTANCE statement, and a conjunction
    /// with one item, an action of the definition it is in, from its bullet (Tool.getActions). The
    /// actions made of it, those from `from` on, are shown as that one; `part` keeps what they are.
    fn hold(&mut self, from: usize, name: &str, params: (String, Vec<(String, Value)>), loc: Loc, module: Name) {
        for a in &mut self.actions[from..] {
            let own = Part {
                name: std::mem::replace(&mut a.name, name.to_string()),
                params: std::mem::replace(&mut a.params, params.0.clone()),
                param_vals: std::mem::replace(&mut a.param_vals, params.1.clone()),
                loc: std::mem::replace(&mut a.loc, loc),
                module: std::mem::replace(&mut a.module, name_str(module).to_string()),
            };
            // (inside something held that is itself inside something held: what it was first)
            a.part.get_or_insert_with(|| Box::new(own));
        }
    }

    /// `nm` and `params`: the definition `e` is in, as TLC names an action of it.
    fn split(&mut self, e: N, ctx: &C, nm: &str, params: &'static [Param], module: &str, within: &InDef) -> R<()> {
        let inner = within.through(e, module);
        let from = self.actions.len();
        self.parts(e, ctx, nm, params, module, &inner)?;
        if let (None, Some((_, loc, m))) = (within.held, inner.held) {
            let shown = self.param_str(params, ctx);
            self.hold(from, nm, shown, loc, m);
        }
        Ok(())
    }
    /// `split`, past what stands in front of `e`.
    fn parts(&mut self, e: N, ctx: &C, nm: &str, params: &'static [Param], module: &str, within: &InDef) -> R<()> {
        let ev = self.ev;
        match &e.e {
            E::Let { defs, body } => return self.split(body, &ev.bind_let(defs, ctx), nm, params, module, within),
            E::App { .. } => {
                let (an, args, r) = app_parts(e).unwrap();
                // An operator of a LET is a definition to TLC like any other: taken apart when its
                // arguments are constants, and otherwise an action named after it, where it is applied.
                // (Not inside what TLC does not take apart.)
                if let (Res::Local, None, Some(d)) = (r, within.held, ev.let_def(ctx, an)) {
                    let m = name(module);
                    let inner = InDef { def: Some((d.name, d.head, m)), body: Some((m, d.body.loc)), held: None };
                    if args.iter().all(|a| self.lvl(a, ctx) == 0) {
                        let attempt: R<bool> = (|| {
                            if let Some((b, c)) = ev.expand_app(e, ctx)? {
                                self.split(b, &c, &an.to_string(), &d.params, module, &inner)?;
                                return Ok(true);
                            }
                            Ok(false)
                        })();
                        match attempt {
                            Ok(true) => return Ok(()),
                            Ok(false) => {}
                            Err(x) if is_tla(&x) => {}
                            Err(x) => return Err(x),
                        }
                    }
                    let cover = InDef { body: None, ..inner }.cover(e, module);
                    self.actions.push(Action { name: an.to_string(), params: String::new(), param_vals: vec![], loc: e.loc, module: module.to_string(), e, ctx: ctx.clone(), cover, part: None });
                    return Ok(());
                }
                if let Res::Def(rd) = r {
                    let d = rd.resolved();
                    if d.builtin.get().is_none() {
                        if args.iter().all(|a| self.lvl(a, ctx) == 0) {
                            let attempt: R<bool> = (|| {
                                if let Some((b, c)) = ev.expand_app(e, ctx)? {
                                    let mut orig = d;
                                    while let Some(inst) = &orig.inst {
                                        orig = inst.orig;
                                    }
                                    let inner = InDef::of(d, within);
                                    let from = self.actions.len();
                                    self.split(b, &c, &an.to_string(), &orig.params, &orig.module.to_string(), &inner)?;
                                    if let (None, Some((_, loc, m))) = (within.held, inner.held) {
                                        // (the parameters of the instances come first: `J(k)!Op(a)` is `J!Op(k,a)`)
                                        let mut vals = vec![];
                                        for (p, a) in d.params.iter().zip(args).take(d.params.len() - orig.params.len()) {
                                            vals.push((p.name.to_string(), ev.eval(a, ctx).unwrap_or(Value::Undef)));
                                        }
                                        vals.extend(self.param_str(&orig.params, &c).1);
                                        let shown: Vec<String> = vals.iter().map(|(_, v)| if matches!(v, Value::Undef) { "?".to_string() } else { fmt(v) }).collect();
                                        let text = if shown.is_empty() { String::new() } else { format!("({})", shown.join(",")) };
                                        self.hold(from, &an.to_string(), (text, vals), loc, m);
                                    }
                                    return Ok(true);
                                }
                                Ok(false)
                            })();
                            match attempt {
                                Ok(true) => return Ok(()),
                                Ok(false) => {}
                                Err(x) if is_tla(&x) => {}
                                Err(x) => return Err(x),
                            }
                        }
                        // (to TLC this is a part of the definition it is written in, named after the operator applied)
                        let cover = if within.held.is_some() { within.cover(e, module) } else { InDef { body: None, ..InDef::of(rd, within) }.cover(e, module) };
                        self.actions.push(Action { name: an.to_string(), params: String::new(), param_vals: vec![], loc: e.loc, module: module.to_string(), e, ctx: ctx.clone(), cover, part: None });
                        return Ok(());
                    }
                }
            }
            E::Quant { forall: false, bounds, body } => {
                let attempt: R<bool> = (|| {
                    let mut ctxs: Vec<C> = vec![];
                    ev.for_bindings(bounds, ctx, &mut |c| {
                        ctxs.push(c.clone());
                        Ok(false)
                    })?;
                    if !ctxs.is_empty() {
                        for c in &ctxs {
                            self.split(body, c, nm, params, module, within)?;
                        }
                        return Ok(true);
                    }
                    Ok(false)
                })();
                match attempt {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(x) if is_tla(&x) => {}
                    Err(x) => return Err(x),
                }
            }
            E::Op(K::Or, a) => {
                for d in a {
                    self.split(d, ctx, nm, params, module, within)?;
                }
                return Ok(());
            }
            _ => {}
        }
        let (params, param_vals) = self.param_str(params, ctx);
        // The definition a constant operator is replaced by (`Op <- MyOp`) is a definition to TLC.
        let replaced = match app_parts(e) {
            Some((_, args, Res::Decl(dc))) if within.held.is_none() => dc.subst.get().map(|d| (d, args)),
            _ => None,
        };
        let cover = match replaced {
            Some((d, args)) => match d.body.get() {
                Some(b) if args.iter().all(|a| self.lvl(a, ctx) == 0) => InDef::of(d, within).cover(b, &d.module.to_string()),
                _ => InDef { body: None, ..InDef::of(d, within) }.cover(e, module),
            },
            None => within.cover(e, module),
        };
        self.actions.push(Action { name: nm.to_string(), params, param_vals, loc: e.loc, module: module.to_string(), e, ctx: ctx.clone(), cover, part: None });
        Ok(())
    }

    /// The value TLC has for a name before it reads the configuration (SpecProcessor.processConstantDefns):
    /// a constant's value, a value the configuration gives a definition, and the value of a definition
    /// without parameters that is constant to TLC (Spec.getLevelBound), evaluated once. None where TLC
    /// keeps the definition: it has parameters, the configuration replaces it by another one, it reads a
    /// variable or an operator TLC puts at the level of a state (TLCGet, Trace), it comes from an
    /// instance, or evaluating it fails (the error then comes when a state is checked). A body that is a
    /// number or a string TLC has made a value already, which the names of the configuration do not
    /// look past and a name inside a property does (`literal`).
    fn tlc_value(&mut self, s: Sym, literal: bool) -> Option<Value> {
        let d = match s {
            Sym::Decl(d) if !d.is_var => return d.value.borrow().clone(),
            Sym::Decl(_) => return None,
            Sym::Def(d) => d,
        };
        if let Some(o) = d.over.get() {
            return match o.builtin.get().map(|b| &b.f) {
                Some(BFn::Const(v)) => Some(v.clone()),
                _ => None,
            };
        }
        if !d.params.is_empty() || d.builtin.get().is_some() || d.inst.is_some() {
            return None;
        }
        let b = d.body.get()?;
        if !literal && matches!(b.e, E::Num(_) | E::Str(..)) {
            return None;
        }
        let key = d as *const Def as usize;
        if let Some(v) = self.consts.get(&key) {
            return v.clone();
        }
        let v = if !constant_bound(b, &mut HashSet::new()) || crate::compile::reads_tlc_state(b, &None) {
            None
        } else {
            let ev = self.ev;
            ev.set_state(&StateData::blank(0), None);
            ev.init_mode.set(false);
            // (TLC normalizes the value, which fails for a set of values it cannot compare)
            ev.eval(b, &None).ok().filter(|v| matches!(v, Value::Bool(_)) || value_word(v).is_ok())
        };
        self.consts.insert(key, v.clone());
        v
    }

    /// The name of a conjunct of a property, or of the body of a quantified one, in TLC's messages: where
    /// it is written. (A conjunct that is the name of a definition is then called by that name.)
    fn part_name(&self, e: N) -> String {
        loc_str(&e.loc, &e.module_str().unwrap_or_default())
    }
    fn process_prop(&mut self, e: N, ctx: &C, nm: &str) -> R<()> {
        let ev = self.ev;
        match &e.e {
            E::Let { defs, body } => return self.process_prop(body, &ev.bind_let(defs, ctx), nm),
            E::App { .. } => {
                let (an, args, r) = app_parts(e).unwrap();
                // a name TLC has a value for: TRUE says nothing, FALSE makes the specification false, and
                // anything else is no property (SpecProcessor.processConfigProps)
                if args.is_empty() && matches!(e.e, E::App { sel: None, .. }) {
                    let v = match r {
                        Res::Def(d) if base_of(ctx).is_none() => self.tlc_value(Sym::Def(d), true),
                        Res::Decl(d) => self.tlc_value(Sym::Decl(d), true),
                        // (a bound variable of a quantifier; an operator's parameter TLC takes apart)
                        Res::Local if ev.let_def(ctx, an).is_none() => ev.lookup_value(ctx, an, None).ok().filter(|v| !matches!(v, Value::Thunk(_) | Value::Closure(_) | Value::DefRef(_))),
                        _ => None,
                    };
                    match v {
                        Some(Value::Bool(true)) => return Ok(()),
                        Some(Value::Bool(false)) => return config_err(format!("The spec is trivially false because {} is false.", an)),
                        Some(v) => return config_err(format!("The operator {}, which equals {},\ncannot be used as a property", an, fmt(&v))),
                        None => {}
                    }
                }
                if let Some((b, c)) = ev.expand_app(e, ctx)? {
                    let nm2 = if args.is_empty() && !matches!(r, Res::Local) { an.to_string() } else { nm.to_string() };
                    return self.process_prop(b, &c, &nm2);
                }
            }
            E::Quant { forall: true, bounds, body } => {
                // TLC takes apart a quantifier whose bounds it can enumerate, whatever its level, and
                // refuses one over nothing (SpecProcessor.processConfigProps)
                let mut ctxs: Vec<C> = vec![];
                let listed = ev.for_bindings(bounds, ctx, &mut |c| {
                    ctxs.push(c.clone());
                    Ok(false)
                });
                match listed {
                    Ok(_) if ctxs.is_empty() => return err("tautology", "Temporal formula is a tautology (its negation is unsatisfiable).".into()),
                    Ok(_) => {
                        // (TLC names a part that has no name of its own by where it is written)
                        let part = self.part_name(body);
                        for c in &ctxs {
                            self.process_prop(body, c, &part)?;
                        }
                        return Ok(());
                    }
                    Err(x) if is_tla(&x) => {}
                    Err(x) => return Err(x),
                }
            }
            // a Boolean written out: TLC's operator TRUE or FALSE, which it has the value of
            E::Bool(true) => return Ok(()),
            E::Bool(false) => return config_err("The spec is trivially false because FALSE is false.".into()),
            E::Op(K::And, a) => {
                for c in a {
                    self.process_prop(c, ctx, &self.part_name(c))?;
                }
                return Ok(());
            }
            E::Op(K::Always, a) => {
                let arg: N = &a[0];
                if arg.is_k(K::BoxAct) {
                    self.implied_actions.push(Pred { name: nm.to_string(), e: arg, ctx: ctx.clone() });
                    return Ok(());
                }
                if self.lvl(arg, ctx) < 2 {
                    let nm2 = match app_parts(arg) {
                        Some((an, args, r)) if args.is_empty() && !matches!(r, Res::Local) => an.to_string(),
                        // (TRUE and FALSE are operators without arguments to TLC)
                        None if matches!(arg.e, E::Bool(_)) => (if matches!(arg.e, E::Bool(true)) { "TRUE" } else { "FALSE" }).to_string(),
                        _ => nm.to_string(),
                    };
                    self.invariants.push(Pred { name: nm2, e: arg, ctx: ctx.clone() });
                    return Ok(());
                }
                self.live_props.push(Pred { name: self.prop.clone(), e, ctx: ctx.clone() });
                return Ok(());
            }
            _ => {}
        }
        let l = self.lvl(e, ctx);
        if l <= 1 {
            self.implied_inits.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
        } else if l == 3 {
            self.live_props.push(Pred { name: self.prop.clone(), e, ctx: ctx.clone() });
        } else {
            return config_err(format!("The property {} is an action-level formula; TLC can only check action properties of the form [][A]_v.", nm));
        }
        Ok(())
    }
}

pub fn build_model(root_name: &str, resolve: SourceResolver, cfg: &Config, host: crate::host::HostRef) -> R<Model> {
    let mut m = build_model_unchecked(root_name, resolve, cfg, host)?;
    match m.refused.take() {
        Some(e) => Err(Box::new(Fail::Tla(e))),
        None => Ok(m),
    }
}

/// TLC's two errors for a numeral (SpecProcessor.processConstants): it has 32-bit integers and no
/// reals, and says so for a numeral anywhere in the modules, used or not.
fn refused_numeral(image: &str) -> TlaError {
    let (kind, msg) = if image.contains('.') { ("real", "TLC can't handle real numbers.") } else { ("number", "TLC can't handle a number this big.") };
    TlaError { msg: format!("{}\n{}", msg, image), loc: None, module: None, kind, in_fcn: false }
}

/// `build_model`, but a model with a numeral TLC refuses is returned, with `refused` set.
pub fn build_model_unchecked(root_name: &str, resolve: SourceResolver, cfg: &Config, host: crate::host::HostRef) -> R<Model> {
    let mut loader = Loader::new(resolve, build_stdlib());
    loader.globals = global_defs();
    // the strings in TLC's order: its own, the modules' tokens, the modules' strings, its own again
    crate::tlcstrings::before_parsing();
    loader.parse_ahead(name(root_name));
    let root = loader.load(name(root_name), None);
    crate::tlcstrings::before_evaluation();
    let root = root?;
    // native overrides for bundled modules
    apply_overrides(&loader);
    let ev = Evaluator::create();
    // anabasis: enable periodic Host::cancelled checks only when the host has a deadline
    crate::eval::set_cancel_enabled(host.has_cancel());
    // TLC stops at such a numeral before it looks at what the configuration names
    if let Some(i) = loader.refused.first() {
        let refused = Some(refused_numeral(i));
        return Ok(Model {
            refused,
            root_name: root_name.to_string(),
            root,
            loader,
            ev,
            vars: vec![],
            inits: vec![],
            init_labels: vec![],
            actions: vec![],
            next_name: String::new(),
            next: None,
            invariants: vec![],
            implied_inits: vec![],
            implied_actions: vec![],
            constraints: vec![],
            action_constraints: vec![],
            fairness: vec![],
            live_props: vec![],
            symmetry: None,
            view: None,
            alias: None,
            postconditions: vec![],
            check_deadlock: true,
        });
    }
    *ev.host.borrow_mut() = host;
    let vars = tlc_variable_order(&root);
    for (i, v) in vars.iter().enumerate() {
        v.idx.set(i as i32);
    }
    ev.nvars.set(vars.len());
    *ev.var_names.borrow_mut() = vars.iter().map(|v| v.name).collect();

    let get_def = |nm: &str, what: &str| -> R<Sym> {
        match root.syms.get(name(nm)) {
            None => config_err(format!("The {} {} specified in the configuration file\nis not defined in the specification.", what, nm)),
            Some(Sym::Decl(d)) if d.is_var => config_err(format!("The {} {} specified in the configuration file\nis not a defined operator.", what, nm)),
            Some(s) => Ok(s),
        }
    };

    // ---- constants ----
    for c in &cfg.constants {
        let scope = match &c.module {
            // `X <- [M]Def`: TLC always has these standard modules in its module table, also when the
            // specification reaches them only through another one (Naturals through Integers)
            Some(m) => loader.modules.get(&name(m)).or_else(|| loader.builtins.get(&name(m)).filter(|_| c.subst.is_some() && ALWAYS_LOADED.contains(&m.as_str()))).cloned(),
            None => Some(root.clone()),
        };
        let s = match scope.and_then(|sc| sc.syms.get(name(&c.name))) {
            Some(s) => s,
            None => {
                if c.subst.is_some() {
                    return config_err(format!("The constant parameter {} is not a constant or operator of the specification.", c.name));
                }
                continue; // e.g. `a = a` just declares a model value
            }
        };
        if let Some(args) = &c.args {
            // F(v1, ..., vn) = value lines define a constant operator by a table
            let d = match s {
                Sym::Decl(d) if !d.is_var => d,
                _ => return config_err(format!("The constant parameter {} is not a constant operator of the specification.", c.name)),
            };
            let existing = d.subst.get().and_then(|sd| sd.builtin.get()).and_then(|b| if let BFn::Table(rows, _) = &b.f { Some(rows) } else { None });
            let rows = match existing {
                Some(rows) => {
                    if rows.borrow()[0].0.len() != args.len() {
                        return config_err(format!("The constant {} is given values with inconsistent arities in the configuration file.", c.name));
                    }
                    rows
                }
                None => {
                    let params = (0..args.len()).map(|i| Param { name: name(&format!("p{}", i)), arity: 0 }).collect();
                    let def = Def::new(d.name, params, None, d.module, [0; 4]);
                    let bi: &'static Builtin = leak(Builtin { f: BFn::Table(RefCell::new(vec![]), d.name), ops: 0, lazy: false, raw: false, arith: 0 });
                    def.builtin.set(Some(bi));
                    d.subst.set(Some(leak(def)));
                    match &bi.f {
                        BFn::Table(rows, _) => rows,
                        _ => unreachable!(),
                    }
                }
            };
            rows.borrow_mut().push((args.clone(), c.value.clone().unwrap()));
            continue;
        }
        if let Some(sub) = &c.subst {
            let target = match root.syms.get(name(sub)) {
                Some(Sym::Def(t)) => t,
                _ => return config_err(format!("The configuration file substitutes for {} with the undefined identifier {}.", c.name, sub)),
            };
            match s {
                Sym::Decl(d) if !d.is_var => d.subst.set(Some(target)),
                Sym::Def(d) => d.over.set(Some(target)),
                _ => {}
            }
        } else {
            match s {
                Sym::Decl(d) if !d.is_var => {
                    if d.arity > 0 {
                        return config_err(format!("The constant operator {} cannot be assigned a value; use <- to substitute an operator.", c.name));
                    }
                    *d.value.borrow_mut() = c.value.clone();
                }
                Sym::Def(d) => {
                    let o = Def::new(d.name, vec![], None, d.module, d.loc);
                    o.builtin.set(Some(leak(Builtin { f: BFn::Const(c.value.clone().unwrap()), ops: 0, lazy: false, raw: false, arith: 0 })));
                    d.over.set(Some(leak(o)));
                }
                _ => {}
            }
        }
    }
    // A constant replaced by a definition that is not constant-level (TLC evaluates the replacement at startup).
    for c in &cfg.constants {
        let sub = match &c.subst {
            Some(s) => s,
            None => continue,
        };
        let scope = match &c.module {
            Some(m) => loader.modules.get(&name(m)).cloned(),
            None => Some(root.clone()),
        };
        let sd = match scope.and_then(|sc| sc.syms.get(name(&c.name))) {
            Some(Sym::Decl(d)) if !d.is_var => match d.subst.get() {
                Some(sd) if sd.params.is_empty() && sd.builtin.get().is_none() => sd,
                _ => continue,
            },
            _ => continue,
        };
        let s0 = ev.st_touch.get();
        ev.set_state(&StateData::blank(0), None);
        ev.init_mode.set(false);
        if let Err(e) = ev.eval(mk_app(sub, Sym::Def(sd)), &None) {
            match &*e {
                Fail::Tla(t) if t.kind == "stack" => continue,
                Fail::Tla(t) => {
                    if def_level(sd) > 0 || ev.st_touch.get() != s0 {
                        return config_err(format!("The configuration file substitutes constant {} with non-constant {} - specifically: {}", c.name, sub, t.msg));
                    }
                }
                _ => return Err(e),
            }
        }
    }
    for c in &root.consts {
        if c.value.borrow().is_none() && c.subst.get().is_none() {
            return config_err(format!("The constant parameter {} is not assigned a value by the configuration file.", c.name));
        }
    }

    // SANY's level check: a temporal operator may not be applied to an action (no "raw TLA")
    {
        let mut errs: Vec<String> = vec![];
        fn walk(x: N, root_name: &str, errs: &mut Vec<String>) {
            if let E::Op(K::Always | K::Eventually | K::LeadsTo | K::Guarantee, a) = &x.e {
                for arg in a {
                    if !arg.is_k(K::BoxAct) && !arg.is_k(K::AngleAct) && level_of(arg) == 2 {
                        let l = arg.loc;
                        errs.push(format!(
                            "line {}, col {} to line {}, col {} of module {}\n\nAction used where only temporal formula or state predicate allowed.",
                            l[0],
                            l[1],
                            l[2],
                            l[3],
                            arg.module_str().unwrap_or_else(|| root_name.to_string())
                        ));
                    }
                }
            }
            for_children(x, &mut |c| walk(c, root_name, errs));
        }
        for mname in &loader.load_order {
            for d in &loader.modules[mname].own_defs {
                if let Some(b) = d.body.get() {
                    walk(b, root_name, &mut errs);
                }
            }
        }
        if !errs.is_empty() {
            return Err(Box::new(Fail::Tla(TlaError {
                msg: format!("Semantic errors:\n\n*** Errors: {}\n\n{}", errs.len(), errs.join("\n\n\n")),
                loc: None,
                module: Some(root_name.to_string()),
                kind: "semantic",
                in_fcn: false,
            })));
        }
    }

    let mut b = Builder { ev, inits: vec![], init_labels: vec![], actions: vec![], invariants: vec![], implied_inits: vec![], implied_actions: vec![], fairness: vec![], live_props: vec![], prop: String::new(), next_pred: None, next_subs: None, consts: HashMap::new() };
    let mut constraints = vec![];
    let mut action_constraints = vec![];
    let mut postconditions = vec![];

    // ---- invariants / constraints ----
    // (TLC refuses an operator with parameters for these before it computes a state: an invariant
    // at once, a constraint, an action constraint and the view after INIT, NEXT and the properties)
    let with_args = |d: Sym, what: &str, n: &str| -> Option<String> {
        let takes = match d {
            Sym::Def(dd) => !dd.params.is_empty(),
            Sym::Decl(dd) => dd.arity > 0,
        };
        takes.then(|| format!("TLC requires {} not to take any argument, but one was given: {}", what, n))
    };
    let mut late_args: Option<String> = None;
    for n in &cfg.invariants {
        let d = get_def(n, "invariant")?;
        if let Some(m) = with_args(d, "invariant", n) {
            return config_err(m);
        }
        if let Sym::Def(dd) = d {
            if def_level(dd) >= 2 {
                return config_err(format!("The invariant {} is not a state predicate (it has primed variables or temporal operators).", n));
            }
        }
        // TLC decides an invariant it has a value for before it computes a state: TRUE it does not
        // check, anything else it refuses (SpecProcessor.processConfigInvariants)
        match b.tlc_value(d, false) {
            Some(Value::Bool(true)) => continue,
            Some(v) => return config_err(format!("The invariant of {} is equal to {}", n, fmt(&v))),
            None => {}
        }
        b.invariants.push(Pred { name: n.clone(), e: mk_app(n, d), ctx: None });
    }
    for n in &cfg.constraints {
        let d = get_def(n, "constraint")?;
        late_args = late_args.or_else(|| with_args(d, "constraint", n));
        constraints.push(Pred { name: n.clone(), e: mk_app(n, d), ctx: None });
    }
    for n in &cfg.action_constraints {
        let d = get_def(n, "action constraint")?;
        late_args = late_args.or_else(|| with_args(d, "action constraint", n));
        action_constraints.push(Pred { name: n.clone(), e: mk_app(n, d), ctx: None });
    }
    let view = match &cfg.view {
        Some(v) => {
            let d = get_def(v, "view")?;
            late_args = late_args.or_else(|| with_args(d, "view function", v));
            Some(Pred { name: v.clone(), e: mk_app(v, d), ctx: None })
        }
        None => None,
    };
    let alias = match &cfg.alias {
        Some(a) => Some(Pred { name: a.clone(), e: mk_app(a, get_def(a, "alias")?), ctx: None }),
        None => None,
    };
    for n in &cfg.postconditions {
        let d = get_def(n, "post condition")?;
        let (loc, module) = body_loc(d);
        postconditions.push(PostCond { possible: false, pred: Pred { name: n.clone(), e: mk_app(n, d), ctx: None }, loc, module });
    }
    // _POSSIBLE P: count how often P holds (state predicates: per generated state; actions: per transition) and
    // require a non-zero count once model checking has finished.
    if !cfg.possible.is_empty() {
        let pm = loader.load(name("_Possible"), None)?;
        let (track, check) = match (pm.syms.get(name("_Track")), pm.syms.get(name("_CheckName"))) {
            (Some(Sym::Def(t)), Some(Sym::Def(c))) => (t, c),
            _ => unreachable!(),
        };
        let strn = |v: &str| -> Node { Node::new([0; 4], E::Str(Rc::from(v), Cell::new(None))) };
        for n in &cfg.possible {
            let sd = match root.syms.get(name(n)) {
                None => return config_err(format!("The possible {} specified in the configuration file\nis not defined in the specification.", n)),
                Some(Sym::Def(d)) => d,
                Some(_) => return config_err(format!("The possible {} specified in the configuration file\nis not a defined operator.", n)),
            };
            if !sd.params.is_empty() {
                return config_err(format!("The possible {} specified in the configuration file\nrequires arguments.", n));
            }
            let lv = def_level(sd);
            if lv >= 3 {
                return config_err(format!("The possible {} specified in the configuration file\nis a temporal formula; only state- and action-level predicates are supported.", n));
            }
            str_id(n);
            let arg0 = Node::new(sd.loc, E::App { name: name(n), args: vec![], sel: None, r: Cell::new(Res::Def(sd)) });
            let e: N = leak(Node::new(sd.loc, E::App { name: name("_Track"), args: vec![arg0, strn(n)], sel: None, r: Cell::new(Res::Def(track)) }));
            let p = Pred { name: n.clone(), e, ctx: None };
            if lv <= 1 {
                constraints.push(p);
            } else {
                action_constraints.push(p);
            }
            let ce: N = leak(Node::new(sd.loc, E::App { name: name("_CheckName"), args: vec![strn(n)], sel: None, r: Cell::new(Res::Def(check)) }));
            let (loc, module) = body_loc(Sym::Def(sd));
            postconditions.push(PostCond { possible: true, pred: Pred { name: n.clone(), e: ce, ctx: None }, loc, module });
        }
    }

    // ---- behaviour spec ----
    if let Some(spec) = &cfg.spec {
        if cfg.init.is_some() || cfg.next.is_some() {
            return config_err("The configuration file cannot specify both INIT/NEXT and SPECIFICATION fields.".into());
        }
        let d = get_def(spec, "specification")?;
        b.process_spec(mk_app(spec, d), &None, spec, &None)?;
    } else {
        if let Some(i) = &cfg.init {
            let d = get_def(i, "initial predicate")?;
            b.init_labels.push(match d {
                Sym::Def(dd) => Cover { def: Some((name(i), dd.head, dd.module)), at: (dd.module, dd.loc), whole: true, key: 0, held: false },
                Sym::Decl(dd) => Cover { def: None, at: (dd.module, [0; 4]), whole: false, key: 0, held: false },
            });
            b.inits.push(Pred { name: i.clone(), e: mk_app(i, d), ctx: None });
        }
        if let Some(nx) = &cfg.next {
            let d = get_def(nx, "next state action")?;
            b.next_pred = Some((mk_app(nx, d), None, nx.clone()));
        }
    }
    // a specification without variables has no behaviours to explore: TLC only checks the assumptions
    if vars.is_empty() {
        b.inits.clear();
        b.init_labels.clear();
        b.next_pred = None;
    }
    let no_behavior = vars.is_empty();
    if b.inits.is_empty() && !no_behavior {
        return config_err("The configuration file did not specify the initial state predicate.".into());
    }
    let no_next = b.next_pred.is_none() && !no_behavior;

    // ---- split Next into actions ----
    let mut next_name = String::new();
    let next = b.next_pred.as_ref().map(|(e, ctx, _)| (*e, ctx.clone()));
    if let Some((e, ctx, nm)) = b.next_pred.take() {
        let nm = if nm.is_empty() { "Action".to_string() } else { nm };
        let held = b.next_subs.take().map(|(loc, m)| (e as *const Node as usize, loc, m));
        // (a step written in the specification is in the module that defines it, which the root module
        // may extend; NEXT names a definition, which says where it is)
        let module = e.module_str().unwrap_or_else(|| root_name.to_string());
        b.split(e, &ctx, &nm, &[], &module, &InDef { held, ..InDef::default() })?;
        if let Some((_, loc, m)) = held {
            b.hold(0, &nm, (String::new(), vec![]), loc, m);
        }
        next_name = match app_parts(e) {
            Some((an, _, Res::Def(_))) => an.to_string(),
            _ => nm,
        };
    }

    // ---- properties ----
    for n in &cfg.properties {
        b.prop = n.to_string();
        let d = get_def(n, "property")?;
        // as an invariant (SpecProcessor.processConfig)
        match b.tlc_value(d, false) {
            Some(Value::Bool(true)) => continue,
            Some(v) => return config_err(format!("The property of {} is equal to {}", n, fmt(&v))),
            None => {}
        }
        b.process_prop(mk_app(n, d), &None, n)?;
    }
    // TLC asks for NEXT only when something is checked on the steps or on every state; without it
    // the search stops at the first state it has to expand (SpecProcessor.processConfig)
    if no_next && !(b.invariants.is_empty() && b.implied_actions.is_empty() && b.live_props.is_empty()) {
        return config_err("The configuration file did not specify the next state predicate.".into());
    }
    if let Some(m) = late_args {
        return config_err(m);
    }

    // ---- symmetry ----
    let mut symmetry = None;
    if let Some(sy) = &cfg.symmetry {
        let d = get_def(sy, "symmetry function")?;
        ev.set_state(&StateData::blank(0), None);
        let v = ev.eval(mk_app(sy, d), &None)?;
        let s = match &v {
            Value::Set(s) => s,
            _ => return config_err(format!("The symmetry operator {} must evaluate to a set of permutations.", sy)),
        };
        type Perm = Vec<(StrId, StrId)>;
        let mut perms: Vec<Perm> = vec![];
        for f in s.elems()? {
            if !is_fcn(f) {
                return config_err("Symmetry function must have model values as domain and range.".into());
            }
            let (dom, rng) = (domain_elems(f)?, fcn_values(f)?);
            let mut m: Perm = vec![];
            let mut identity = true;
            for i in 0..dom.len() {
                match (&dom[i], &rng[i]) {
                    (Value::Model(x), Value::Model(y)) => {
                        m.push((*x, *y));
                        if x != y {
                            identity = false;
                        }
                    }
                    _ => return config_err("Symmetry function must have model values as domain and range.".into()),
                }
            }
            if !identity {
                perms.push(m);
            }
        }
        // close the generators under composition (TLC computes the generated group)
        let key = |m: &Perm| -> Vec<(u32, u32)> {
            let mut k: Vec<(u32, u32)> = m.iter().filter(|(a, b)| a != b).map(|(a, b)| (a.0, b.0)).collect();
            k.sort();
            k
        };
        let mut seen: HashSet<Vec<(u32, u32)>> = HashSet::new();
        seen.insert(vec![]);
        let mut group: Vec<Perm> = vec![];
        for g in perms {
            if seen.insert(key(&g)) {
                group.push(g);
            }
        }
        let gens = group.clone();
        let mut i = 0;
        while i < group.len() {
            // anabasis: the group of several interchangeable sets grows as the product of their
            // factorials, and each element is composed with every generator; a deadline stops it
            // here, at every element (see `Host::cancelled`)
            if ev.host.borrow().cancelled() {
                return config_err(crate::host::CANCELLED.to_string());
            }
            for g in &gens {
                let mut c: Perm = vec![];
                for (a, bb) in &group[i] {
                    let t = g.iter().find(|x| x.0 == *bb).map(|x| x.1).unwrap_or(*bb);
                    c.push((*a, t));
                }
                for (a, bb) in g {
                    if !c.iter().any(|x| x.0 == *a) {
                        c.push((*a, *bb));
                    }
                }
                if seen.insert(key(&c)) {
                    group.push(c);
                }
            }
            i += 1;
        }
        if !group.is_empty() {
            symmetry = Some(group.into_iter().map(|p| p.into_iter().filter(|(a, b)| a != b).collect::<HashMap<_, _>>()).collect());
        }
    }

    Ok(Model {
        refused: None,
        root_name: root_name.to_string(),
        root,
        loader,
        ev,
        vars,
        inits: b.inits,
        init_labels: b.init_labels,
        actions: b.actions,
        next_name,
        next,
        invariants: b.invariants,
        implied_inits: b.implied_inits,
        implied_actions: b.implied_actions,
        constraints,
        action_constraints,
        fairness: b.fairness,
        live_props: b.live_props,
        symmetry,
        view,
        alias,
        postconditions,
        check_deadlock: cfg.check_deadlock.unwrap_or(true),
    })
}

/// Level of an expression in a context: like level_of, but looks through locally bound thunks.
pub fn expr_level(ev: &Evaluator, e: N, ctx: &C) -> i8 {
    let mut seen: HashSet<*const Node> = HashSet::new();
    fn go(ev: &Evaluator, n: N, c: &C, seen: &mut HashSet<*const Node>) -> i8 {
        let mut l = level_of(n);
        if l >= 3 {
            return l;
        }
        visit(ev, n, c, seen, &mut l);
        l
    }
    fn visit(ev: &Evaluator, x: N, cc: &C, seen: &mut HashSet<*const Node>, l: &mut i8) {
        if *l >= 3 {
            return;
        }
        if let E::App { name, r, .. } = &x.e {
            let base = base_of(cc);
            match r.get() {
                Res::Local => {
                    if let Ok(Value::Thunk(lz)) = ev.lookup_value(cc, *name, None) {
                        if seen.insert(lz.e as *const Node) {
                            *l = (*l).max(go(ev, lz.e, &lz.ctx, seen));
                        }
                    }
                }
                Res::Decl(_) if base.is_some() => {
                    if let Some(Value::Thunk(lz)) = ev.env_lookup(&base, *name) {
                        if seen.insert(lz.e as *const Node) {
                            *l = (*l).max(go(ev, lz.e, &lz.ctx, seen));
                        }
                    }
                }
                Res::Def(d) if base.is_some() && d.builtin.get().is_none() => {
                    if let Some(body) = d.body.get() {
                        if seen.insert(body as *const Node) {
                            visit(ev, body, &base, seen, l);
                        }
                    }
                }
                _ => {}
            }
        }
        for_children(x, &mut |c| visit(ev, c, cc, seen, l));
    }
    go(ev, e, ctx, &mut seen)
}

// TLC lists variables in the iteration order of SANY's symbol Hashtable for the root module, so the
// order depends on Java's String.hashCode of each name and on the table capacity, which in turn
// depends on how many symbols the module context holds. Reproduced here so that printed states match.
fn std_symbols(m: &str) -> Option<usize> {
    Some(match m {
        "Naturals" => 12,
        "Integers" => 2,
        "Reals" => 3,
        "Sequences" => 8,
        "FiniteSets" => 2,
        "TLC" => 14,
        "Bags" => 12,
        "TLCExt" => 14,
        "Randomization" => 4,
        _ => return None,
    })
}
fn java_hash(s: &str) -> i64 {
    let mut h: i32 = 0;
    for u in s.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(u as i32);
    }
    (h & 0x7fffffff) as i64
}
pub fn tlc_variable_order(root: &ModuleInfo) -> Vec<&'static Decl> {
    // SANY keeps the symbols of the module in a java.util.Hashtable, and TLC lists the variables in the
    // order that table enumerates them. Replay how the table is filled, keeping only the variables: a
    // symbol goes to the head of its bucket's chain, and when the table is three quarters full it grows
    // to 2n+1 buckets, re-inserting from the last bucket to the first and each chain from its head.
    // (`chains[b]` holds a chain with its head last.)
    struct Table {
        cap: usize,
        count: usize,
        chains: Vec<Vec<&'static Decl>>,
    }
    impl Table {
        fn put(&mut self, var: Option<&'static Decl>) {
            if self.count >= self.cap * 3 / 4 {
                self.cap = self.cap * 2 + 1;
                let old = std::mem::replace(&mut self.chains, vec![vec![]; self.cap]);
                for chain in old.into_iter().rev() {
                    for d in chain.into_iter().rev() {
                        self.chains[(java_hash(&d.name.to_string()) % self.cap as i64) as usize].push(d);
                    }
                }
            }
            if let Some(d) = var {
                self.chains[(java_hash(&d.name.to_string()) % self.cap as i64) as usize].push(d);
            }
            self.count += 1;
        }
    }
    let mut t = Table { cap: 11, count: 0, chains: vec![vec![]; 11] };
    for _ in 0..72 {
        t.put(None); // built-in operators in SANY's initial context
    }
    let mut std: Vec<Name> = vec![];
    let mut seen: HashSet<usize> = HashSet::new();
    for (_, sym) in &root.syms.items {
        let key = match sym {
            Sym::Decl(d) => *d as *const Decl as usize,
            Sym::Def(d) => *d as *const Def as usize,
        };
        if !seen.insert(key) {
            continue;
        }
        match sym {
            // the symbols of a standard module come in together, where its first one is met
            Sym::Def(d) if d.builtin.get().is_some() && std_symbols(&d.module.to_string()).is_some() => {
                if !std.contains(&d.module) {
                    std.push(d.module);
                    for _ in 0..std_symbols(&d.module.to_string()).unwrap() {
                        t.put(None);
                    }
                }
            }
            Sym::Decl(d) if d.is_var => t.put(Some(*d)),
            _ => t.put(None),
        }
    }
    // the table is enumerated from the last bucket and from each chain's head, and TLC reverses that
    let mut v: Vec<&'static Decl> = t.chains.into_iter().flatten().collect();
    for d in &root.vars {
        if !v.iter().any(|x| std::ptr::eq(*x, *d)) {
            v.push(*d);
        }
    }
    v
}
