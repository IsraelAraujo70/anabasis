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
}
// anabasis: defer invalid POSTCONDITION (undefined, parameterized, or constant-folded) until
// postcondition evaluation so behavior matches TLC 1.8.0 (#158).
pub enum PostCondKind {
    Valid(Pred),
    Invalid(String),
}
pub struct PostCond {
    pub possible: bool,
    pub kind: PostCondKind,
    pub loc: Loc,
    pub module: String,
}
pub struct Model {
    pub root_name: String,
    pub root: Rc<ModuleInfo>,
    pub loader: Loader,
    pub ev: &'static Evaluator,
    pub vars: Vec<&'static Decl>,
    pub inits: Vec<Pred>,
    pub actions: Vec<Action>,
    // anabasis: the name of the steps of Next that are not an operator of their own (see `split`).
    pub next_name: String,
    pub invariants: Vec<Pred>,
    pub implied_inits: Vec<Pred>,
    pub implied_actions: Vec<Pred>,
    pub constraints: Vec<Pred>,
    pub action_constraints: Vec<Pred>,
    pub fairness: Vec<Pred>,
    pub live_props: Vec<Pred>,
    pub symmetry: Option<Vec<HashMap<StrId, StrId>>>,
    pub view: Option<Pred>,
    // anabasis: TLC 1.8.0 does not fail setup on an undefined ALIAS; it runs and prints each trace
    // state with `_ALIASEvalError = "..."`.
    pub alias: Option<Result<Pred, String>>,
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
    leak(Node::new(loc, E::App { name: name(nm), args: vec![], sel: None, r: Cell::new(r), implicit: false }))
}

struct Builder {
    ev: &'static Evaluator,
    inits: Vec<Pred>,
    actions: Vec<Action>,
    invariants: Vec<Pred>,
    implied_inits: Vec<Pred>,
    implied_actions: Vec<Pred>,
    fairness: Vec<Pred>,
    live_props: Vec<Pred>,
    next_pred: Option<(N, C, String)>,
}

fn is_tla(e: &Fail) -> bool {
    matches!(e, Fail::Tla(_))
}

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

    fn process_spec(&mut self, e: N, ctx: &C, nm: &str) -> R<()> {
        let ev = self.ev;
        match &e.e {
            E::Let { defs, body } => return self.process_spec(body, &ev.bind_let(defs, ctx), nm),
            E::App { .. } => {
                if let Some((b, c)) = ev.expand_app(e, ctx)? {
                    let (an, args, r) = app_parts(e).unwrap();
                    let nm2 = if args.is_empty() && !matches!(r, Res::Local) { an.to_string() } else { nm.to_string() };
                    if self.lvl(b, &c) <= 1 {
                        self.inits.push(Pred { name: nm2, e: b, ctx: c });
                        return Ok(());
                    }
                    return self.process_spec(b, &c, &nm2);
                }
            }
            E::Op(K::And, a) => {
                for c in a {
                    self.process_spec(c, ctx, nm)?;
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
            self.inits.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
        } else if l == 3 {
            self.fairness.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
        } else {
            return config_err("TLC cannot handle a conjunct of the specification that is an action formula outside [][...]_v.".into());
        }
        Ok(())
    }

    fn param_str(&self, def: Option<&'static Def>, ctx: &C) -> (String, Vec<(String, Value)>) {
        let def = match def {
            Some(d) if !d.params.is_empty() => d,
            _ => return (String::new(), vec![]),
        };
        let mut vals = vec![];
        let mut pairs = vec![];
        for p in &def.params {
            let v = self.ev.lookup_value(ctx, p.name, None).and_then(|b| self.ev.unthunk(&b));
            vals.push(v.as_ref().map(fmt).unwrap_or_else(|_| "?".to_string()));
            pairs.push((p.name.to_string(), v.unwrap_or(Value::Undef)));
        }
        (format!("({})", vals.join(",")), pairs)
    }

    fn split(&mut self, e: N, ctx: &C, nm: &str, def: Option<&'static Def>, module: &str) -> R<()> {
        let ev = self.ev;
        match &e.e {
            E::Let { defs, body } => return self.split(body, &ev.bind_let(defs, ctx), nm, def, module),
            E::App { .. } => {
                let (an, args, r) = app_parts(e).unwrap();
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
                                    self.split(b, &c, &an.to_string(), Some(orig), &orig.module.to_string())?;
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
                        self.actions.push(Action { name: an.to_string(), params: String::new(), param_vals: vec![], loc: e.loc, module: module.to_string(), e, ctx: ctx.clone() });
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
                            self.split(body, c, nm, def, module)?;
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
                    self.split(d, ctx, nm, def, module)?;
                }
                return Ok(());
            }
            _ => {}
        }
        let (params, param_vals) = self.param_str(def, ctx);
        self.actions.push(Action { name: nm.to_string(), params, param_vals, loc: e.loc, module: module.to_string(), e, ctx: ctx.clone() });
        Ok(())
    }

    fn process_prop(&mut self, e: N, ctx: &C, nm: &str) -> R<()> {
        let ev = self.ev;
        match &e.e {
            E::Let { defs, body } => return self.process_prop(body, &ev.bind_let(defs, ctx), nm),
            E::App { .. } => {
                if let Some((b, c)) = ev.expand_app(e, ctx)? {
                    let (an, args, r) = app_parts(e).unwrap();
                    let nm2 = if args.is_empty() && !matches!(r, Res::Local) { an.to_string() } else { nm.to_string() };
                    return self.process_prop(b, &c, &nm2);
                }
            }
            E::Quant { forall: true, bounds, body } => {
                if self.lvl(e, ctx) == 3 {
                    let attempt: R<()> = (|| {
                        let mut ctxs: Vec<C> = vec![];
                        ev.for_bindings(bounds, ctx, &mut |c| {
                            ctxs.push(c.clone());
                            Ok(false)
                        })?;
                        for c in &ctxs {
                            self.process_prop(body, c, nm)?;
                        }
                        Ok(())
                    })();
                    match attempt {
                        Ok(()) => return Ok(()),
                        Err(x) if is_tla(&x) => {}
                        Err(x) => return Err(x),
                    }
                }
            }
            E::Op(K::And, a) => {
                for c in a {
                    self.process_prop(c, ctx, nm)?;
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
                        _ => nm.to_string(),
                    };
                    self.invariants.push(Pred { name: nm2, e: arg, ctx: ctx.clone() });
                    return Ok(());
                }
                self.live_props.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
                return Ok(());
            }
            _ => {}
        }
        let l = self.lvl(e, ctx);
        if l <= 1 {
            self.implied_inits.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
        } else if l == 3 {
            self.live_props.push(Pred { name: nm.to_string(), e, ctx: ctx.clone() });
        } else {
            return config_err(format!("The property {} is an action-level formula; TLC can only check action properties of the form [][A]_v.", nm));
        }
        Ok(())
    }
}

pub fn build_model(root_name: &str, resolve: SourceResolver, cfg: &Config, host: crate::host::HostRef) -> R<Model> {
    let mut loader = Loader::new(resolve, build_stdlib());
    loader.globals = global_defs();
    // anabasis: use SANY's two-phase BFS loader so standard modules and pre-module built-ins
    // are interned in TLC's order before the spec's string literals (#156).
    let root = loader.load_root(name(root_name))?;
    // native overrides for bundled modules
    apply_overrides(&loader);
    let ev = Evaluator::create();
    // anabasis: enable periodic Host::cancelled checks only when the host has a deadline
    crate::eval::set_cancel_enabled(host.has_cancel());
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
                    let def = Def::new(d.name, params, None, d.module, false, [0; 4]);
                    let bi: &'static Builtin = leak(Builtin { f: BFn::Table(RefCell::new(vec![]), d.name), ops: 0, lazy: false, arith: 0 });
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
                    let o = Def::new(d.name, vec![], None, d.module, false, d.loc);
                    o.builtin.set(Some(leak(Builtin { f: BFn::Const(c.value.clone().unwrap()), ops: 0, lazy: false, arith: 0 })));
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
            })));
        }
    }

    let mut b = Builder { ev, inits: vec![], actions: vec![], invariants: vec![], implied_inits: vec![], implied_actions: vec![], fairness: vec![], live_props: vec![], next_pred: None };
    let mut constraints = vec![];
    let mut action_constraints = vec![];
    let mut postconditions = vec![];

    // ---- invariants / constraints ----
    for n in &cfg.invariants {
        let d = get_def(n, "invariant")?;
        // anabasis: evaluate constant-level invariants during setup, as TLC's SpecProcessor does,
        // so a constant invariant that is FALSE (or a non-boolean config constant / non-literal
        // constant expression) stops with exit 151 instead of exit 12 / 75 / false pass.
        let (is_const, is_literal_nonbool) = match d {
            Sym::Def(dd) => {
                if !dd.params.is_empty() {
                    return config_err(format!("The invariant {} cannot take arguments.", n));
                }
                if def_level(dd) >= 2 {
                    return config_err(format!("The invariant {} is not a state predicate (it has primed variables or temporal operators).", n));
                }
                // anabasis: TLC 1.8.0 skips constant-folding defs that syntactically reference
                // dynamic TLC ops (e.g. lazy `IF FALSE THEN TLCGet(...) ELSE FALSE`), whereas
                // TLC 1.7.4 only skips them if evaluation actually touches impure state (#158).
                let skip_dynamic = crate::intern::tlc_180_order() && def_has_tlc_dynamic_op(dd);
                let is_const = def_level(dd) == 0 && !skip_dynamic && dd.over.get().map_or(true, |o| o.builtin.get().is_some());
                let is_lit = dd.over.get().is_none() && {
                    let mut orig = dd;
                    while let Some(inst) = &orig.inst {
                        orig = inst.orig;
                    }
                    matches!(orig.body.get().map(|b| &b.e), Some(E::Num(_) | E::Str(..)))
                };
                (is_const, is_lit)
            }
            Sym::Decl(dc) => {
                if dc.arity > 0 {
                    return config_err(format!("The invariant {} cannot take arguments.", n));
                }
                (dc.subst.get().is_none(), false)
            }
        };
        let pred_e = mk_app(n, d);
        if is_const && !is_worker() {
            let (s0, p0) = (ev.st_touch.get(), ev.pr_touch.get());
            let saved_regs = ev.registers.borrow().clone();
            ev.set_state(&StateData::blank(0), None);
            ev.init_mode.set(false);
            let probe = ev.eval(pred_e, &None);
            // anabasis: discard any TLCSet side effects from probing a constant-level invariant
            // during setup so they cannot leak into ASSUME evaluation (#158).
            *ev.registers.borrow_mut() = saved_regs;
            match probe {
                Ok(Value::Bool(true)) if ev.st_touch.get() == s0 && ev.pr_touch.get() == p0 => {
                    continue;
                }
                Ok(v) if ev.st_touch.get() == s0 && ev.pr_touch.get() == p0 && !is_literal_nonbool => {
                    return config_err(format!("The invariant of {} is equal to {}", n, fmt(&v)));
                }
                Err(e) if matches!(&*e, Fail::Tla(t) if t.msg == crate::host::CANCELLED) => {
                    return Err(e);
                }
                _ => {}
            }
        }
        b.invariants.push(Pred { name: n.clone(), e: pred_e, ctx: None });
    }
    for n in &cfg.constraints {
        constraints.push(Pred { name: n.clone(), e: mk_app(n, get_def(n, "constraint")?), ctx: None });
    }
    for n in &cfg.action_constraints {
        action_constraints.push(Pred { name: n.clone(), e: mk_app(n, get_def(n, "action constraint")?), ctx: None });
    }
    let view = match &cfg.view {
        Some(v) => Some(Pred { name: v.clone(), e: mk_app(v, get_def(v, "view")?), ctx: None }),
        None => None,
    };
    // anabasis: TLC 1.8.0 keeps running on an undefined ALIAS and prints `_ALIASEvalError` on each
    // trace state instead of exiting 151 during setup.
    let alias = match &cfg.alias {
        Some(a) => Some(match get_def(a, "alias") {
            Ok(sym) => Ok(Pred { name: a.clone(), e: mk_app(a, sym), ctx: None }),
            Err(e) => match *e {
                Fail::Tla(t) => Err(t.msg),
                other => return Err(Box::new(other)),
            },
        }),
        None => None,
    };
    // anabasis: TLC 1.8.0 validates POSTCONDITION after model checking (not during setup):
    // undefined, parameterized, and constant-folded postconditions raise a RuntimeException at
    // postcondition time (exit 255 on a passing run, 1 after a liveness violation, 151 after an
    // initial-state invariant violation, ignored after non-initial safety/deadlock) (#158).
    for n in &cfg.postconditions {
        let mut pc_kind = None;
        let mut pc_loc = ([0; 4], root_name.to_string());
        match root.syms.get(name(n)) {
            None => {
                pc_kind = Some(PostCondKind::Invalid(format!("The post condition {} specified in the configuration file\nis not defined in the specification.", n)));
            }
            Some(sym) => {
                let d_opt: Option<&'static Def> = match sym {
                    Sym::Def(d) => Some(d),
                    Sym::Decl(dc) => {
                        if dc.is_var {
                            pc_kind = Some(PostCondKind::Invalid(format!("The post condition {} specified in the configuration file\nis not defined in the specification.", n)));
                            None
                        } else if dc.arity > 0 {
                            pc_kind = Some(PostCondKind::Invalid(format!("TLC requires post condition not to take any argument, but one was given: {}", n)));
                            None
                        } else if let Some(sd) = dc.subst.get() {
                            Some(sd)
                        } else {
                            pc_kind = Some(PostCondKind::Invalid(format!("The post condition {} cannot be a constant.", n)));
                            None
                        }
                    }
                };
                if let Some(d) = d_opt {
                    let d = d.over.get().unwrap_or(d);
                    if !d.params.is_empty() {
                        pc_kind = Some(PostCondKind::Invalid(format!("TLC requires post condition not to take any argument, but one was given: {}", n)));
                    } else {
                        pc_loc = body_loc(Sym::Def(d));
                        let pred_e = mk_app(n, Sym::Def(d));
                        let is_const_folded = if def_level(d) == 0 && !def_has_tlc_dynamic_op(d) && !is_worker() {
                            let (s0, p0) = (ev.st_touch.get(), ev.pr_touch.get());
                            let saved_regs = ev.registers.borrow().clone();
                            ev.set_state(&StateData::blank(0), None);
                            ev.init_mode.set(false);
                            ev.prime_depth.set(0);
                            ev.call_depth.set(0);
                            let probe = ev.eval(pred_e, &None);
                            *ev.registers.borrow_mut() = saved_regs;
                            match probe {
                                Ok(_) if ev.st_touch.get() == s0 && ev.pr_touch.get() == p0 => true,
                                Err(e) if matches!(&*e, Fail::Tla(t) if t.msg == crate::host::CANCELLED) => return Err(e),
                                _ => false,
                            }
                        } else {
                            false
                        };
                        if is_const_folded {
                            pc_kind = Some(PostCondKind::Invalid(format!("The post condition {} cannot be a constant.", n)));
                        } else {
                            pc_kind = Some(PostCondKind::Valid(Pred { name: n.clone(), e: pred_e, ctx: None }));
                        }
                    }
                }
            }
        }
        postconditions.push(PostCond { possible: false, kind: pc_kind.unwrap(), loc: pc_loc.0, module: pc_loc.1 });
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
            let arg0 = Node::new(sd.loc, E::App { name: name(n), args: vec![], sel: None, r: Cell::new(Res::Def(sd)), implicit: false });
            let e: N = leak(Node::new(sd.loc, E::App { name: name("_Track"), args: vec![arg0, strn(n)], sel: None, r: Cell::new(Res::Def(track)), implicit: false }));
            let p = Pred { name: n.clone(), e, ctx: None };
            if lv <= 1 {
                constraints.push(p);
            } else {
                action_constraints.push(p);
            }
            let ce: N = leak(Node::new(sd.loc, E::App { name: name("_CheckName"), args: vec![strn(n)], sel: None, r: Cell::new(Res::Def(check)), implicit: false }));
            let (loc, module) = body_loc(Sym::Def(sd));
            postconditions.push(PostCond { possible: true, kind: PostCondKind::Valid(Pred { name: n.clone(), e: ce, ctx: None }), loc, module });
        }
    }

    // ---- behaviour spec ----
    if let Some(spec) = &cfg.spec {
        if cfg.init.is_some() || cfg.next.is_some() {
            return config_err("The configuration file cannot specify both INIT/NEXT and SPECIFICATION fields.".into());
        }
        let d = get_def(spec, "specification")?;
        b.process_spec(mk_app(spec, d), &None, spec)?;
    } else {
        if let Some(i) = &cfg.init {
            let d = get_def(i, "initial predicate")?;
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
        b.next_pred = None;
    }
    let no_behavior = (cfg.spec.is_none() && cfg.init.is_none() && cfg.next.is_none()) || vars.is_empty();
    if b.inits.is_empty() && !no_behavior {
        return config_err("The configuration file did not specify the initial state predicate.".into());
    }
    if b.next_pred.is_none() && cfg.spec.is_none() && !no_behavior {
        return config_err("The configuration file did not specify the next state predicate.".into());
    }

    // ---- split Next into actions ----
    let mut next_name = String::new();
    if let Some((e, ctx, nm)) = b.next_pred.take() {
        let nm = if nm.is_empty() { "Action".to_string() } else { nm };
        b.split(e, &ctx, &nm, None, root_name)?;
        next_name = match app_parts(e) {
            Some((an, _, Res::Def(_))) => an.to_string(),
            _ => nm,
        };
    }

    // ---- properties ----
    for n in &cfg.properties {
        b.process_prop(mk_app(n, get_def(n, "property")?), &None, n)?;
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
        root_name: root_name.to_string(),
        root,
        loader,
        ev,
        vars,
        inits: b.inits,
        actions: b.actions,
        next_name,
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

// anabasis: whether `d` syntactically/transitively references a dynamic TLC operator that
// TLC 1.8.0's SpecProcessor keeps out of constant folding (so POSTCONDITION does not reject it
// as "cannot be a constant") (#158).
fn def_has_tlc_dynamic_op(d: &'static Def) -> bool {
    fn visit_def(d: &'static Def, seen: &mut HashSet<usize>) -> bool {
        let d = d.over.get().unwrap_or(d);
        if !seen.insert(d as *const Def as usize) {
            return false;
        }
        if d.builtin.get().is_some() {
            let nm = name_str(d.name);
            if matches!(
                &*nm,
                "TLCGet" | "TLCSet" | "TLCGetOrDefault" | "TLCGetAndSet" | "TLCDefer" | "JavaTime" | "RandomElement" | "TLCCache" | "_CheckName" | "_Track"
            ) {
                return true;
            }
        }
        if let Some(inst) = &d.inst {
            if visit_def(inst.orig, seen) || inst.substs.iter().any(|s| visit_node(s.e, seen)) {
                return true;
            }
        }
        d.body.get().is_some_and(|b| visit_node(b, seen))
    }
    fn visit_bounds(bounds: &[Bound], seen: &mut HashSet<usize>) -> bool {
        bounds.iter().any(|b| b.set.as_ref().is_some_and(|s| visit_node(s, seen)))
    }
    fn visit_node(n: &Node, seen: &mut HashSet<usize>) -> bool {
        match &n.e {
            E::Num(_) | E::Str(_, _) | E::Bool(_) | E::At | E::StepRef | E::AssumeProve(..) => false,
            E::App { args, r, .. } => {
                let target = match r.get() {
                    Res::Def(d) => visit_def(d, seen),
                    Res::Decl(dc) => dc.subst.get().is_some_and(|sd| visit_def(sd, seen)),
                    Res::Local | Res::None => false,
                };
                target || args.iter().any(|a| visit_node(a, seen))
            }
            E::Op(_, args) => args.iter().any(|a| visit_node(a, seen)),
            E::Case { arms, other } => {
                arms.iter().any(|(c, e)| visit_node(c, seen) || visit_node(e, seen))
                    || other.as_ref().is_some_and(|o| visit_node(o, seen))
            }
            E::Let { defs, body } => {
                defs.iter().any(|d| match d {
                    LetDef::Def(def) => visit_node(&def.body, seen),
                    LetDef::Inst(inst) => {
                        let defs_hit = inst.inst_defs.get().is_some_and(|ds| ds.iter().any(|d| visit_def(d, seen)));
                        let substs_hit = match inst.inst_substs.get() {
                            Some(ss) => ss.iter().any(|s| visit_node(s.e, seen)),
                            None => inst.substs.iter().any(|(_, e)| visit_node(e, seen)),
                        };
                        defs_hit || substs_hit
                    }
                }) || visit_node(body, seen)
            }
            E::Quant { bounds, body, .. } | E::FnDef { bounds, body, .. } => {
                visit_bounds(bounds, seen) || visit_node(body, seen)
            }
            E::Choose { bound, body } => {
                bound.set.as_ref().is_some_and(|s| visit_node(s, seen)) || visit_node(body, seen)
            }
            E::SetFilter { bound, pred } => {
                bound.set.as_ref().is_some_and(|s| visit_node(s, seen)) || visit_node(pred, seen)
            }
            E::SetMap { e, bounds } => visit_node(e, seen) || visit_bounds(bounds, seen),
            E::Rec(fields, _) | E::RecSet(fields) => fields.iter().any(|(_, e)| visit_node(e, seen)),
            E::Except { base, updates } => {
                visit_node(base, seen)
                    || updates.iter().any(|(path, val)| {
                        path.iter().any(|p| visit_node(p, seen)) || visit_node(val, seen)
                    })
            }
            E::FnApp { f, args } => visit_node(f, seen) || args.iter().any(|a| visit_node(a, seen)),
            E::Dot { e, .. } | E::Lambda { body: e, .. } | E::TQuant { body: e, .. } => visit_node(e, seen),
        }
    }
    visit_def(d, &mut HashSet::new())
}
