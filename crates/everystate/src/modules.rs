//! Module loading, symbol tables and static name resolution (port of modules.ts).
use crate::ast::*;
use crate::eval::{Ctx, Evaluator};
use crate::intern::*;
use crate::parser::parse_module;
use crate::value::Value;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

pub struct Decl {
    pub is_var: bool,
    pub name: Name,
    pub arity: usize,
    pub idx: Cell<i32>, // variable index (vars only; assigned for the root module)
    pub module: Name,
    pub value: RefCell<Option<Value>>,     // constants: value from the config
    pub subst: Cell<Option<&'static Def>>, // constants: replaced by a definition (C <- Def)
}

pub type NativeFn = fn(&Evaluator, &[Value]) -> R<Value>;
pub enum BFn {
    Native(NativeFn),
    Const(Value),
    /// constant operator defined by `F(v1, ..., vn) = value` lines in the config
    Table(RefCell<Vec<(Vec<Value>, Value)>>, Name),
}
pub struct Builtin {
    pub f: BFn,
    pub ops: u32,   // bit i set: argument i is operator-valued
    pub lazy: bool, // receives unevaluated thunks
    /// with `lazy`: each thunk is the argument as written, never what a name in it is bound to (TLCCache
    /// scopes its cache by the level of the expression it is given)
    pub raw: bool,
    /// integer operators the evaluator computes inline: 1 +, 2 -, 3 <, 4 >, 5 <=, 6 >= (0: none)
    pub arith: u8,
}

pub struct Inst {
    pub orig: &'static Def,
    /// the INSTANCE statement this operator comes from
    pub loc: Loc,
    pub substs: Rc<Vec<InstSubst>>,
    pub nparams: usize,
    pub env_cache: RefCell<Option<Option<Rc<Ctx>>>>,
}

pub struct Def {
    pub name: Name,
    pub params: Vec<Param>,
    pub body: Cell<Option<N>>,
    pub module: Name,
    pub loc: Loc,
    /// The left-hand side of the definition: for an operator of an INSTANCE, that of the instance
    /// (the statement, when it has no name). TLC's coverage report names an action by it.
    pub head: Loc,
    pub builtin: Cell<Option<&'static Builtin>>,
    pub inst: Option<Inst>,
    pub cache: RefCell<Option<Value>>,
    pub level: Cell<i8>,
    pub constant: Cell<i8>, // cache of def_constant (-1 unknown)
    pub over: Cell<Option<&'static Def>>, // config replacement (Op <- Other)
    refs: RefCell<Option<(Refs, usize)>>, // cache of def_refs
    pub enabled_only: RefCell<Vec<Option<bool>>>,
}
impl Def {
    pub fn new(name: Name, params: Vec<Param>, body: Option<N>, module: Name, loc: Loc) -> Def {
        Def {
            name,
            params,
            body: Cell::new(body),
            module,
            loc,
            head: loc,
            builtin: Cell::new(None),
            inst: None,
            cache: RefCell::new(None),
            level: Cell::new(-1),
            constant: Cell::new(-1),
            over: Cell::new(None),
            refs: RefCell::new(None),
            enabled_only: RefCell::new(Vec::new()),
        }
    }
    #[inline]
    pub fn resolved(&'static self) -> &'static Def {
        match self.over.get() {
            Some(d) => d,
            None => self,
        }
    }
}
pub fn leak<T>(x: T) -> &'static T {
    // anabasis: allocate in the per-run arena so in-process runs free leaked AST/module objects
    crate::arena::leak(x)
}

#[derive(Copy, Clone)]
pub enum Sym {
    Decl(&'static Decl),
    Def(&'static Def),
}
impl Sym {
    fn same(&self, o: &Sym) -> bool {
        match (self, o) {
            (Sym::Decl(a), Sym::Decl(b)) => std::ptr::eq(*a, *b),
            (Sym::Def(a), Sym::Def(b)) => std::ptr::eq(*a, *b),
            _ => false,
        }
    }
    pub fn module(&self) -> Name {
        match self {
            Sym::Decl(d) => d.module,
            Sym::Def(d) => d.module,
        }
    }
    fn is_inst(&self) -> bool {
        matches!(self, Sym::Def(d) if d.inst.is_some())
    }
}

/// Insertion-ordered map (JS Map semantics: re-setting a key keeps its position).
#[derive(Default, Clone)]
pub struct OrdMap {
    idx: FxHashMap<Name, usize>,
    pub items: Vec<(Name, Sym)>,
}
impl OrdMap {
    pub fn get(&self, k: Name) -> Option<Sym> {
        self.idx.get(&k).map(|&i| self.items[i].1)
    }
    pub fn set(&mut self, k: Name, v: Sym) {
        match self.idx.get(&k) {
            Some(&i) => self.items[i].1 = v,
            None => {
                self.idx.insert(k, self.items.len());
                self.items.push((k, v));
            }
        }
    }
}

pub struct Assume {
    pub e: N,
    pub module: Name,
    /// AXIOM: parsed and resolved like ASSUME, but TLC does not evaluate it (SpecProcessor.assumptionIsAxiom).
    pub axiom: bool,
}

#[derive(Default)]
pub struct ModuleInfo {
    pub name: Option<Name>,
    pub syms: OrdMap,
    pub exports: OrdMap,
    // anabasis: exported non-local named INSTANCE prefixes (propagated by EXTENDS only),
    // ASSUME..PROVE theorem names (propagated by EXTENDS and unnamed INSTANCE), and
    // named ASSUME/THEOREM origin modules (for unnamed INSTANCE collision checks)
    pub exported_insts: Vec<Name>,
    pub exported_theorems: Vec<(Name, Name)>,
    pub exported_facts: HashMap<Name, Name>,
    pub consts: Vec<&'static Decl>,
    pub vars: Vec<&'static Decl>,
    pub assumes: Vec<&'static Assume>,
    pub own_defs: Vec<&'static Def>,
    /// The names the module's own text introduces, with the position (line, column) where that ends:
    /// SANY reads a module from top to bottom, and a name can be used only after its declaration, its
    /// definition or a RECURSIVE declaration of it.
    pub usable: FxHashMap<Name, (u32, u32)>,
}

pub type SourceResolver = Box<dyn Fn(&str) -> Option<String>>;

type Scope = Vec<(Name, bool, Option<LocalDef>)>;

pub struct Loader {
    /// name resolution: the entries of the scope that cannot be used where it is now (see `E::Let`)
    hidden: Vec<usize>,
    pub modules: HashMap<Name, Rc<ModuleInfo>>,
    pub builtins: HashMap<Name, Rc<ModuleInfo>>,
    pub resolve_source: SourceResolver,
    pub load_order: Vec<Name>,
    /// the numerals TLC refuses, of the modules loaded, in that order (`ModuleNode.refused`)
    pub refused: Vec<Rc<str>>,
    loading: HashSet<Name>,
    pub globals: OrdMap,
    extra_sources: HashMap<String, String>,
    /// name resolution: the identifiers bound and the labels met since the enclosing definition or label
    lab: (Vec<Name>, Vec<Name>),
    /// Modules `parse_ahead` read and `load` has not asked for yet (None: no source was found).
    ahead: HashMap<Name, Option<R<&'static ModuleNode>>>,
    /// Of every module read so far: the modules it extends and those it instantiates, and its strings.
    rel: HashMap<Name, (Vec<Name>, Vec<Name>, Vec<Rc<str>>)>,
    /// The names of the theorems read so far that are an ASSUME ... PROVE: the parser dropped what they
    /// state, so `T!1` cannot be resolved.
    assume_prove: HashSet<Name>,
}

fn sem_err<T>(msg: String, loc: Option<Loc>, module: Name) -> R<T> {
    Err(Box::new(Fail::Tla(TlaError { msg, loc, module: Some(name_str(module).to_string()), kind: "semantic", in_fcn: false })))
}

/// Where the name of an application at `l` is: SANY points at the name alone, not at its arguments.
fn name_loc(l: Loc, nm: Name) -> Loc {
    [l[0], l[1], l[0], l[1] + (name_str(nm).chars().count() as u32).max(1) - 1]
}

// anabasis: module context and lexical scope stack for SANY proof-body checking (#172).
struct ProofEnv<'a> {
    info: &'a ModuleInfo,
    own_decls: &'a HashSet<Name>,
    ext_decls: &'a HashMap<Name, (bool, usize)>,
    rec_decls: &'a HashMap<Name, usize>,
    inst_prefixes: &'a HashSet<Name>,
    facts: &'a HashMap<Name, Name>,
    inner: &'a HashMap<Name, Rc<ModuleInfo>>,
}

#[derive(Default)]
struct ProofScope {
    local: Vec<Name>,
    local_non_def: Vec<Name>,
    local_arities: Vec<(Name, usize)>,
    local_facts: Vec<(Name, Name)>,
}

impl ProofScope {
    fn mark(&self) -> (usize, usize, usize, usize) {
        (self.local.len(), self.local_non_def.len(), self.local_arities.len(), self.local_facts.len())
    }
    fn truncate(&mut self, m: (usize, usize, usize, usize)) {
        self.local.truncate(m.0);
        self.local_non_def.truncate(m.1);
        self.local_arities.truncate(m.2);
        self.local_facts.truncate(m.3);
    }
    fn push_non_def(&mut self, nm: Name) {
        self.local.push(nm);
        self.local_non_def.push(nm);
    }
    fn push_def(&mut self, nm: Name, arity: usize) {
        self.local.push(nm);
        self.local_arities.push((nm, arity));
    }
    fn push_fact(&mut self, nm: Name, origin: Name) {
        self.local.push(nm);
        self.local_facts.push((nm, origin));
    }
    fn def_arity(&self, nm: Name) -> Option<usize> {
        self.local_arities.iter().rev().find(|(n, _)| *n == nm).map(|(_, a)| *a)
    }
    fn fact_origin(&self, nm: Name) -> Option<Name> {
        self.local_facts.iter().rev().find(|(n, _)| *n == nm).map(|(_, o)| *o)
    }
}

// anabasis: SANY rejects any local binding (bound variable, parameter, LET definition/instance)
// whose name is already declared or defined in the enclosing scope.
fn check_local_bind(nm: Name, loc: Loc, visible: &HashSet<Name>, local: &mut Vec<Name>, me: Name) -> R<()> {
    if visible.contains(&nm) || local.contains(&nm) {
        return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(loc), me);
    }
    local.push(nm);
    Ok(())
}

fn check_bound_vars(b: &Bound, loc: Loc, visible: &HashSet<Name>, local: &mut Vec<Name>, me: Name) -> R<()> {
    if let Some(ns) = &b.names {
        for x in ns {
            check_local_bind(*x, loc, visible, local, me)?;
        }
    } else if let Some(t) = &b.tuple {
        for x in t {
            check_local_bind(*x, loc, visible, local, me)?;
        }
    }
    Ok(())
}

fn check_expr_scope(n: &Node, visible: &HashSet<Name>, local: &mut Vec<Name>, me: Name) -> R<()> {
    match &n.e {
        E::Num(_) | E::Str(..) | E::Bool(_) | E::At | E::StepRef => {}
        E::AssumeProve(items, prove) => {
            let mark = local.len();
            for item in items {
                match item {
                    AssumeItem::New(nm, set) => {
                        if let Some(s) = set {
                            check_expr_scope(s, visible, local, me)?;
                        }
                        check_local_bind(*nm, n.loc, visible, local, me)?;
                    }
                    AssumeItem::Expr(e) => check_expr_scope(e, visible, local, me)?,
                }
            }
            check_expr_scope(prove, visible, local, me)?;
            local.truncate(mark);
        }
        E::App { args, .. } | E::Op(_, args) => {
            for a in args {
                check_expr_scope(a, visible, local, me)?;
            }
        }
        E::Case { arms, other } => {
            for (c, e) in arms {
                check_expr_scope(c, visible, local, me)?;
                check_expr_scope(e, visible, local, me)?;
            }
            if let Some(o) = other {
                check_expr_scope(o, visible, local, me)?;
            }
        }
        E::Quant { bounds, body, .. } | E::SetMap { e: body, bounds } => {
            for b in bounds {
                if let Some(s) = &b.set {
                    check_expr_scope(s, visible, local, me)?;
                }
            }
            let mark = local.len();
            for b in bounds {
                check_bound_vars(b, n.loc, visible, local, me)?;
            }
            check_expr_scope(body, visible, local, me)?;
            local.truncate(mark);
        }
        E::FnDef { bounds, body, recname, .. } => {
            for b in bounds {
                if let Some(s) = &b.set {
                    check_expr_scope(s, visible, local, me)?;
                }
            }
            let mark = local.len();
            if let Some(rn) = recname {
                local.push(*rn);
            }
            for b in bounds {
                check_bound_vars(b, n.loc, visible, local, me)?;
            }
            check_expr_scope(body, visible, local, me)?;
            local.truncate(mark);
        }
        E::Choose { bound, body } | E::SetFilter { bound, pred: body } => {
            if let Some(s) = &bound.set {
                check_expr_scope(s, visible, local, me)?;
            }
            let mark = local.len();
            check_bound_vars(bound, n.loc, visible, local, me)?;
            check_expr_scope(body, visible, local, me)?;
            local.truncate(mark);
        }
        E::TQuant { names, body } => {
            let mark = local.len();
            for nm in names {
                check_local_bind(*nm, n.loc, visible, local, me)?;
            }
            check_expr_scope(body, visible, local, me)?;
            local.truncate(mark);
        }
        E::Lambda { params, body } => {
            let mark = local.len();
            for p in params {
                check_local_bind(p.name, n.loc, visible, local, me)?;
            }
            check_expr_scope(body, visible, local, me)?;
            local.truncate(mark);
        }
        E::Let { defs, body } => {
            let mark = local.len();
            let mut let_recs: HashMap<Name, usize> = HashMap::new();
            for d in defs.iter() {
                let recs = match d {
                    LetDef::Def(dn) => &dn.let_rec,
                    LetDef::Inst(inst) => &inst.let_rec,
                };
                for r in recs {
                    check_local_bind(r.name, n.loc, visible, local, me)?;
                    let_recs.insert(r.name, r.arity);
                }
                match d {
                    LetDef::Def(dn) => {
                        if let Some(&want) = let_recs.get(&dn.name) {
                            if dn.params.len() != want {
                                return sem_err(format!("RECURSIVE declaration '{}' has arity {}, but definition has {} in module {}", dn.name, want, dn.params.len(), me), Some(dn.loc), me);
                            }
                        } else if visible.contains(&dn.name) || local.contains(&dn.name) {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", dn.name, me), Some(dn.loc), me);
                        }
                        let pmark = local.len();
                        for p in &dn.params {
                            if p.name == dn.name {
                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", p.name, me), Some(dn.loc), me);
                            }
                            check_local_bind(p.name, dn.loc, visible, local, me)?;
                        }
                        check_expr_scope(&dn.body, visible, local, me)?;
                        local.truncate(pmark);
                        if let_recs.remove(&dn.name).is_none() {
                            local.push(dn.name);
                        }
                    }
                    LetDef::Inst(inst) => {
                        if let Some(nm) = inst.name {
                            if visible.contains(&nm) || local.contains(&nm) {
                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(inst.loc), me);
                            }
                        }
                        let pmark = local.len();
                        for p in &inst.params {
                            if inst.name == Some(p.name) {
                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", p.name, me), Some(inst.loc), me);
                            }
                            check_local_bind(p.name, inst.loc, visible, local, me)?;
                        }
                        for (_, se) in &inst.substs {
                            check_expr_scope(se, visible, local, me)?;
                        }
                        local.truncate(pmark);
                        if let Some(nm) = inst.name {
                            local.push(nm);
                        }
                    }
                }
            }
            if let Some((&nm, _)) = let_recs.iter().next() {
                return sem_err(format!("RECURSIVE declaration '{}' has no matching definition in module {}", nm, me), Some(n.loc), me);
            }
            check_expr_scope(body, visible, local, me)?;
            local.truncate(mark);
        }
        E::Rec(fields, _) | E::RecSet(fields) => {
            for (_, e) in fields {
                check_expr_scope(e, visible, local, me)?;
            }
        }
        E::Except { base, updates } => {
            check_expr_scope(base, visible, local, me)?;
            for (path, val) in updates {
                for p in path {
                    check_expr_scope(p, visible, local, me)?;
                }
                check_expr_scope(val, visible, local, me)?;
            }
        }
        E::FnApp { f, args } => {
            check_expr_scope(f, visible, local, me)?;
            for a in args {
                check_expr_scope(a, visible, local, me)?;
            }
        }
        E::Dot { e, .. } => check_expr_scope(e, visible, local, me)?,
    }
    Ok(())
}

fn contains_ptr<T>(v: &[&'static T], x: &'static T) -> bool {
    v.iter().any(|y| std::ptr::eq(*y, x))
}

impl Loader {
    pub fn new(resolve_source: SourceResolver, builtins: HashMap<Name, Rc<ModuleInfo>>) -> Loader {
        Loader { hidden: vec![], modules: HashMap::new(), builtins, resolve_source, load_order: vec![], refused: vec![], loading: HashSet::new(), globals: OrdMap::default(), extra_sources: HashMap::new(), lab: Default::default(), ahead: HashMap::new(), rel: HashMap::new(), assume_prove: HashSet::new() }
    }

    fn scan_extra_modules(&mut self, src: &str) {
        // /^[ \t]*-{4,}[ \t]*MODULE[ \t]+(\w+)[ \t]*-{4,}/gm
        let mut first = true;
        let mut offset = 0usize;
        let mut nl = 0usize;
        for line in src.split('\n') {
            let b = line.as_bytes();
            let mut i = 0;
            let ws = |i: &mut usize| {
                while *i < b.len() && (b[*i] == b' ' || b[*i] == b'\t') {
                    *i += 1;
                }
            };
            let dashes = |i: &mut usize| -> bool {
                let s = *i;
                while *i < b.len() && b[*i] == b'-' {
                    *i += 1;
                }
                *i - s >= 4
            };
            ws(&mut i);
            let mut found: Option<String> = None;
            if dashes(&mut i) {
                ws(&mut i);
                if line[i..].starts_with("MODULE") {
                    i += 6;
                    let s = i;
                    ws(&mut i);
                    if i > s {
                        let w = i;
                        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                            i += 1;
                        }
                        if i > w {
                            let word = &line[w..i];
                            ws(&mut i);
                            if dashes(&mut i) {
                                found = Some(word.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(w) = found {
                if first {
                    first = false;
                } else if !self.extra_sources.contains_key(&w) {
                    self.extra_sources.insert(w, "\n".repeat(nl) + &src[offset..]);
                }
            }
            offset += line.len() + 1;
            nl += 1;
        }
    }

    /// Finds the source of a module and parses it (None: there is no source).
    fn parse(&mut self, name: Name) -> Option<R<&'static ModuleNode>> {
        let mut src = (self.resolve_source)(&name_str(name));
        // A file may hold several top-level modules; the later ones are found by name when no file exists.
        match &src {
            None => src = self.extra_sources.get(&*name_str(name)).cloned(),
            Some(s) => {
                let s = s.clone();
                self.scan_extra_modules(&s)
            }
        }
        Some(parse_module(&src?, &name_str(name)).map(|m| &*leak(m)))
    }

    /// Reads every module the root module depends on, in the order SANY does (SpecObj.loadSpec), and
    /// then interns their strings in the order of SANY's semantic analysis: the order of TLC's strings
    /// follows from both (see "String order" in ARCHITECTURE.md). Nothing is reported here: `load`
    /// takes the modules from `ahead` and reports what is wrong with them where it always did.
    pub fn parse_ahead(&mut self, root: Name) {
        if !self.read(root) {
            return;
        }
        // TLC makes every root module extend this one
        self.rel.get_mut(&root).unwrap().0.push(name(crate::tlcstrings::TRACE_MODULE));
        // One module at a time: the first unread one named after EXTENDS, looking from the root down;
        // when there is none, the first one named after INSTANCE.
        while let Some(m) = self.unread(root, false, &mut HashSet::new()).or_else(|| self.unread(root, true, &mut HashSet::new())) {
            // SANY stops at a module it cannot find or parse
            if !self.read(m) {
                return;
            }
        }
        crate::tlcstrings::before_semantics();
        self.intern_strings(root, &mut HashSet::new());
    }
    fn read(&mut self, m: Name) -> bool {
        let mut rel = (vec![], vec![], vec![]);
        let mut ok = true;
        let std = if self.builtins.contains_key(&m) || &*name_str(m) == crate::tlcstrings::TRACE_MODULE { crate::tlcstrings::std_module(&name_str(m)) } else { None };
        if let Some(std) = std {
            // a module implemented in Rust: its tokens are those of TLC's module
            for t in std.tokens {
                str_id(t);
            }
            rel = (std.extends.iter().map(|x| name(x)).collect(), std.insts.iter().map(|x| name(x)).collect(), std.strings.iter().map(|x| Rc::from(*x)).collect());
        } else if !self.builtins.contains_key(&m) {
            let p = self.parse(m);
            match &p {
                Some(Ok(ast)) => rel = (ast.rel.0.clone(), ast.rel.1.clone(), ast.strings.clone()),
                _ => ok = false,
            }
            self.ahead.insert(m, p);
        }
        self.rel.insert(m, rel);
        ok
    }
    /// SANY's findNextUnresolvedExtention (`inst` false) and findNextUnresolvedInstantiation.
    fn unread(&self, m: Name, inst: bool, seen: &mut HashSet<Name>) -> Option<Name> {
        if !seen.insert(m) {
            return None;
        }
        let (exts, insts, _) = self.rel.get(&m)?;
        let own = if inst { insts } else { exts };
        if let Some(x) = own.iter().find(|x| !self.rel.contains_key(x)) {
            return Some(*x);
        }
        exts.iter().chain(insts.iter()).find_map(|x| self.unread(*x, inst, seen))
    }
    /// The order of SANY's semantic analysis (SpecObj.calculateDependencies): what a module extends,
    /// what it instantiates, then the module.
    fn intern_strings(&self, m: Name, seen: &mut HashSet<Name>) {
        if !seen.insert(m) {
            return;
        }
        if let Some((exts, insts, strs)) = self.rel.get(&m) {
            for x in exts.iter().chain(insts.iter()) {
                self.intern_strings(*x, seen);
            }
            for s in strs {
                str_id(s);
            }
        }
    }

    pub fn load(&mut self, name: Name, from: Option<Name>) -> R<Rc<ModuleInfo>> {
        if let Some(m) = self.modules.get(&name) {
            return Ok(m.clone());
        }
        if let Some(b) = self.builtins.get(&name) {
            let b = b.clone();
            self.modules.insert(name, b.clone());
            return Ok(b);
        }
        if self.loading.contains(&name) {
            return sem_err(format!("Circular dependency among modules involving {}", name), None, name);
        }
        let parsed = match self.ahead.remove(&name) {
            Some(p) => p,
            None => self.parse(name),
        };
        let ast = match parsed {
            Some(a) => a,
            None => {
                let msg = format!("Cannot find source file for module {}{}.", name, from.map(|f| format!(" imported in module {}", f)).unwrap_or_default());
                return Err(Box::new(Fail::Tla(TlaError { msg, loc: None, module: from.map(|f| name_str(f).to_string()), kind: "semantic", in_fcn: false })));
            }
        };
        self.loading.insert(name);
        let ast = ast?;
        if ast.name != name {
            return sem_err(format!("File name '{}' does not match the name '{}' of the top level module it contains.", name, ast.name), None, name);
        }
        let info = Rc::new(self.process(ast, None, None)?);
        self.loading.remove(&name);
        self.modules.insert(name, info.clone());
        self.load_order.push(name);
        self.refused.extend(ast.refused.iter().cloned());
        Ok(info)
    }

    fn process(&mut self, ast: &'static ModuleNode, outer: Option<&ModuleInfo>, outer_visible: Option<&HashSet<Name>>) -> R<ModuleInfo> {
        let mut info = ModuleInfo { name: Some(ast.name), ..Default::default() };
        if let Some(o) = outer {
            for (k, v) in &o.syms.items {
                info.syms.set(*k, *v);
            }
        }
        let mut inner: HashMap<Name, Rc<ModuleInfo>> = HashMap::new();
        // anabasis: track symbols visible in textual order to reject duplicate or shadowed
        // declarations, definitions, parameters, bound variables, and LET bindings as SANY does.
        let mut visible: HashSet<Name> = self.globals.items.iter().map(|(k, _)| *k).collect();
        let mut ext_decls: HashMap<Name, (bool, usize)> = HashMap::new();
        let mut own_decls: HashSet<Name> = HashSet::new();
        let mut rec_decls: HashMap<Name, usize> = HashMap::new();
        let mut inst_prefixes: HashSet<Name> = HashSet::new();
        let mut facts: HashMap<Name, Name> = HashMap::new();
        if let Some(ov) = outer_visible {
            visible.extend(ov.iter().copied());
        }
        fn add(info: &mut ModuleInfo, outer: Option<&ModuleInfo>, me: Name, name: Name, sym: Sym, local: bool, loc: Loc) -> R<()> {
            if let Some(prev) = info.syms.get(name) {
                if !prev.same(&sym) {
                    let own = sym.module() == me && !sym.is_inst();
                    let prev_own = prev.module() == me && !prev.is_inst();
                    if !own {
                        return Ok(()); // imported symbols: first one wins
                    }
                    if prev_own && !outer.map_or(false, |o| o.syms.get(name).map_or(false, |x| x.same(&prev))) {
                        return sem_err(format!("Multiply-defined symbol '{}' in module {}", name, me), Some(loc), me);
                    }
                }
            }
            info.syms.set(name, sym);
            if !local {
                info.exports.set(name, sym);
            }
            Ok(())
        }
        let me = ast.name;
        for m in &ast.extends {
            let ext = self.load(*m, Some(me))?;
            for (k, v) in &ext.exports.items {
                add(&mut info, outer, me, *k, *v, false, [0; 4])?;
                visible.insert(*k);
                if let Sym::Decl(d) = v {
                    // anabasis: first EXTENDS declaration wins in SANY; keep earlier decl kind/arity (#172)
                    ext_decls.entry(*k).or_insert((d.is_var, d.arity));
                }
            }
            for nm in &ext.exported_insts {
                visible.insert(*nm);
                inst_prefixes.insert(*nm);
                if !info.exported_insts.contains(nm) {
                    info.exported_insts.push(*nm);
                }
            }
            for &(nm, origin) in &ext.exported_theorems {
                visible.insert(nm);
                facts.entry(nm).or_insert(origin);
                if !info.exported_theorems.iter().any(|(n, _)| *n == nm) {
                    info.exported_theorems.push((nm, origin));
                }
            }
            for (&nm, &origin) in &ext.exported_facts {
                facts.entry(nm).or_insert(origin);
                info.exported_facts.entry(nm).or_insert(origin);
            }
            // anabasis: only add a declaration from EXTENDS to consts/vars when it won in info.syms
            // (first EXTENDS wins in SANY, #172).
            for c in &ext.consts {
                if matches!(info.syms.get(c.name), Some(Sym::Decl(winner)) if std::ptr::eq(winner, *c))
                    && !contains_ptr(&info.consts, c)
                {
                    info.consts.push(c);
                }
            }
            for v in &ext.vars {
                if matches!(info.syms.get(v.name), Some(Sym::Decl(winner)) if std::ptr::eq(winner, *v))
                    && !contains_ptr(&info.vars, v)
                {
                    info.vars.push(v);
                }
            }
            for a in &ext.assumes {
                if !contains_ptr(&info.assumes, a) {
                    info.assumes.push(a);
                }
            }
        }
        let mut resolve_later: Vec<(&'static InstNode, Rc<Vec<InstSubst>>)> = vec![];
        let mut theorem_defs: Vec<&'static Def> = vec![];
        // the statements of the theorems without a name
        let mut theorems: Vec<N> = vec![];
        let mut recursive: HashSet<Name> = HashSet::new();
        for u in &ast.units {
            match u {
                Unit::Variables(names, loc) => {
                    for n in names {
                        // anabasis: re-declaring an EXTENDS VARIABLE reuses the inherited decl;
                        // shadowing anything else or declaring twice in one module is a SANY error
                        if ext_decls.get(n) == Some(&(true, 0)) && !own_decls.contains(n) {
                            own_decls.insert(*n);
                            continue;
                        }
                        if visible.contains(n) {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", n, me), None, me);
                        }
                        visible.insert(*n);
                        own_decls.insert(*n);
                        info.usable.insert(*n, (loc[2], loc[3]));
                        let d = leak(Decl { is_var: true, name: *n, arity: 0, idx: Cell::new(-1), module: me, value: RefCell::new(None), subst: Cell::new(None) });
                        info.vars.push(d);
                        add(&mut info, outer, me, *n, Sym::Decl(d), false, [0; 4])?;
                    }
                }
                Unit::Constants(decls, loc) => {
                    for p in decls {
                        // anabasis: re-declaring an EXTENDS CONSTANT reuses the inherited decl;
                        // shadowing anything else or declaring twice in one module is a SANY error
                        if ext_decls.get(&p.name) == Some(&(false, p.arity)) && !own_decls.contains(&p.name) {
                            own_decls.insert(p.name);
                            continue;
                        }
                        if visible.contains(&p.name) {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", p.name, me), None, me);
                        }
                        visible.insert(p.name);
                        own_decls.insert(p.name);
                        info.usable.insert(p.name, (loc[2], loc[3]));
                        let d = leak(Decl { is_var: false, name: p.name, arity: p.arity, idx: Cell::new(-1), module: me, value: RefCell::new(None), subst: Cell::new(None) });
                        info.consts.push(d);
                        add(&mut info, outer, me, p.name, Sym::Decl(d), false, [0; 4])?;
                    }
                }
                Unit::Def(dn) => {
                    // anabasis: reject redefining an in-scope symbol, RECURSIVE arity mismatch, or shadowing in params/body
                    if let Some(&want) = rec_decls.get(&dn.name) {
                        if dn.params.len() != want {
                            return sem_err(format!("RECURSIVE declaration '{}' has arity {}, but definition has {} in module {}", dn.name, want, dn.params.len(), me), Some(dn.loc), me);
                        }
                    } else if visible.contains(&dn.name) {
                        return sem_err(format!("Multiply-defined symbol '{}' in module {}", dn.name, me), Some(dn.loc), me);
                    }
                    let mut local = Vec::with_capacity(dn.params.len());
                    for p in &dn.params {
                        if p.name == dn.name {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", p.name, me), Some(dn.loc), me);
                        }
                        check_local_bind(p.name, dn.loc, &visible, &mut local, me)?;
                    }
                    check_expr_scope(&dn.body, &visible, &mut local, me)?;
                    rec_decls.remove(&dn.name);
                    visible.insert(dn.name);
                    // SANY makes the operator when it reads RECURSIVE, never LOCAL, and the definition
                    // only fills it in: a LOCAL on the definition is ignored
                    let local = dn.local && !recursive.contains(&dn.name);
                    let mut def = Def::new(dn.name, dn.params.clone(), Some(&dn.body), me, dn.loc);
                    def.head = dn.head;
                    let def = leak(def);
                    add(&mut info, outer, me, dn.name, Sym::Def(def), local, dn.loc)?;
                    info.own_defs.push(def);
                    // (usable after the definition, or already after a RECURSIVE declaration)
                    info.usable.entry(dn.name).or_insert((dn.loc[2], dn.loc[3]));
                }
                Unit::Instance(u) => {
                    // anabasis: reject shadowing in named instance name, parameters, or substitution bodies
                    if let Some(nm) = u.name {
                        if visible.contains(&nm) {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(u.loc), me);
                        }
                    }
                    let mut local = Vec::with_capacity(u.params.len());
                    for p in &u.params {
                        if u.name == Some(p.name) {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", p.name, me), Some(u.loc), me);
                        }
                        check_local_bind(p.name, u.loc, &visible, &mut local, me)?;
                    }
                    for (_, se) in &u.substs {
                        check_expr_scope(se, &visible, &mut local, me)?;
                    }
                    // importInstance
                    let m = match inner.get(&u.module) {
                        Some(m) => m.clone(),
                        None => self.load(u.module, Some(me))?,
                    };
                    let mut explicit: HashMap<Name, N> = HashMap::new();
                    for (sn, se) in &u.substs {
                        if !m.consts.iter().any(|c| c.name == *sn) && !m.vars.iter().any(|v| v.name == *sn) {
                            return sem_err(format!("Substitution target '{}' is not a CONSTANT or VARIABLE of module {}", sn, u.module), Some(u.loc), me);
                        }
                        explicit.insert(*sn, se);
                    }
                    let mut substs: Vec<InstSubst> = vec![];
                    for d in m.consts.iter().chain(m.vars.iter()) {
                        let e: N = match explicit.get(&d.name) {
                            Some(e) => e,
                            None => leak(Node::new(u.loc, E::App { name: d.name, args: vec![], sel: None, r: Cell::new(Res::None) })),
                        };
                        substs.push(InstSubst { name: d.name, e });
                    }
                    let substs = Rc::new(substs);
                    let prefix = u.name;
                    for (nm, sym) in &m.exports.items {
                        let sd = match sym {
                            Sym::Def(d) => *d,
                            _ => continue,
                        };
                        // anabasis: unnamed INSTANCE cannot collide with VARIABLE, CONSTANT, RECURSIVE,
                        // named INSTANCE prefixes, named THEOREM/ASSUME (unless same origin), or
                        // an existing operator of different arity
                        if prefix.is_none() {
                            if own_decls.contains(nm) || ext_decls.contains_key(nm) || rec_decls.contains_key(nm) || inst_prefixes.contains(nm) {
                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(u.loc), me);
                            }
                            let incoming_fact = m.exported_facts.get(nm).copied();
                            let existing_fact = facts.get(nm).copied();
                            if (incoming_fact.is_some() || existing_fact.is_some())
                                && visible.contains(nm)
                                && (incoming_fact.is_none() || existing_fact != incoming_fact)
                            {
                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(u.loc), me);
                            }
                            if let Some(Sym::Def(prev)) = info.syms.get(*nm) {
                                if prev.params.len() != sd.params.len() + u.params.len() {
                                    return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(u.loc), me);
                                }
                            }
                        }
                        let dname = match prefix {
                            Some(p) => name(&format!("{}!{}", p, nm)),
                            None => *nm,
                        };
                        // (a name the module has already, such as an operator of a module it extends
                        // too, could be used before the instance)
                        if info.syms.get(dname).is_none() {
                            info.usable.entry(dname).or_insert((u.loc[2], u.loc[3]));
                        }
                        if sd.builtin.get().is_some() && prefix.is_none() {
                            add(&mut info, outer, me, *nm, *sym, u.local, sd.loc)?;
                            continue;
                        }
                        if substs.is_empty() && u.params.is_empty() && prefix.is_none() {
                            add(&mut info, outer, me, *nm, *sym, u.local, sd.loc)?;
                            continue;
                        }
                        let mut params = u.params.clone();
                        params.extend(sd.params.iter().cloned());
                        let mut def = Def::new(dname, params, None, me, sd.loc);
                        def.head = u.head;
                        def.inst = Some(Inst { orig: sd, loc: u.loc, substs: substs.clone(), nparams: u.params.len(), env_cache: RefCell::new(None) });
                        let def = leak(def);
                        add(&mut info, outer, me, dname, Sym::Def(def), u.local, sd.loc)?;
                    }
                    if let Some(nm) = prefix {
                        visible.insert(nm);
                        inst_prefixes.insert(nm);
                        if !u.local && !info.exported_insts.contains(&nm) {
                            info.exported_insts.push(nm);
                        }
                    } else {
                        for (nm, sym) in &m.exports.items {
                            if matches!(sym, Sym::Def(_)) {
                                visible.insert(*nm);
                            }
                        }
                        for &(nm, origin) in &m.exported_theorems {
                            if visible.contains(&nm) && facts.get(&nm).copied() != Some(origin) {
                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(u.loc), me);
                            }
                            visible.insert(nm);
                            facts.insert(nm, origin);
                            if !u.local && !info.exported_theorems.iter().any(|(n, _)| *n == nm) {
                                info.exported_theorems.push((nm, origin));
                            }
                        }
                        for (&nm, &origin) in &m.exported_facts {
                            facts.entry(nm).or_insert(origin);
                            if !u.local {
                                info.exported_facts.entry(nm).or_insert(origin);
                            }
                        }
                    }
                    resolve_later.push((u, substs));
                }
                Unit::Assume { name: nm, e, loc, axiom } => {
                    // anabasis: check shadowing inside ASSUME/AXIOM expression and name
                    check_expr_scope(e, &visible, &mut vec![], me)?;
                    if let Some(nm) = nm {
                        if visible.contains(nm) {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(*loc), me);
                        }
                        visible.insert(*nm);
                        facts.insert(*nm, me);
                        info.exported_facts.insert(*nm, me);
                    }
                    info.assumes.push(leak(Assume { e, module: me, axiom: *axiom }));
                    if let Some(nm) = nm {
                        let def = leak(Def::new(*nm, vec![], Some(e), me, *loc));
                        add(&mut info, outer, me, *nm, Sym::Def(def), false, *loc)?;
                        info.usable.entry(*nm).or_insert((loc[2], loc[3]));
                    }
                }
                Unit::Theorem { name: nm, e, proof, loc } => {
                    // anabasis: check shadowing inside THEOREM expression (including ASSUME..PROVE), name, and proof body (#172)
                    check_expr_scope(e, &visible, &mut vec![], me)?;
                    if let Some(nm) = nm {
                        if visible.contains(nm) {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(*loc), me);
                        }
                        visible.insert(*nm);
                        facts.insert(*nm, me);
                        info.exported_facts.insert(*nm, me);
                        if matches!(e.e, E::AssumeProve(..)) {
                            if !info.exported_theorems.iter().any(|(n, _)| n == nm) {
                                info.exported_theorems.push((*nm, me));
                            }
                            self.assume_prove.insert(*nm);
                        } else {
                            let def = leak(Def::new(*nm, vec![], Some(e), me, *loc));
                            add(&mut info, outer, me, *nm, Sym::Def(def), false, *loc)?;
                            info.usable.entry(*nm).or_insert((loc[2], loc[3]));
                            info.own_defs.push(def);
                            theorem_defs.push(def);
                        }
                    } else {
                        theorems.push(e);
                    }
                    if let Some(proof) = proof {
                        let mut ps = ProofScope::default();
                        if let E::AssumeProve(items, _) = &e.e {
                            for item in items {
                                if let AssumeItem::New(n, _) = item {
                                    ps.push_non_def(*n);
                                }
                            }
                        }
                        let env = ProofEnv {
                            info: &info,
                            own_decls: &own_decls,
                            ext_decls: &ext_decls,
                            rec_decls: &rec_decls,
                            inst_prefixes: &inst_prefixes,
                            facts: &facts,
                            inner: &inner,
                        };
                        self.check_proof_scope(proof, &visible, &mut ps, me, &env)?;
                    }
                }
                Unit::Use(exprs) => {
                    for e in exprs {
                        check_expr_scope(e, &visible, &mut vec![], me)?;
                    }
                }
                Unit::Module(m) => {
                    let i = self.process(m, Some(&info), Some(&visible))?;
                    inner.insert(m.name, Rc::new(i));
                }
                Unit::Recursive(decls, loc) => {
                    // anabasis: RECURSIVE puts names (and arities) in scope immediately in textual order
                    for p in decls {
                        if visible.contains(&p.name) {
                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", p.name, me), None, me);
                        }
                        visible.insert(p.name);
                        rec_decls.insert(p.name, p.arity);
                        recursive.insert(p.name);
                        info.usable.entry(p.name).or_insert((loc[2], loc[3]));
                    }
                }
            }
        }
        // anabasis: every module-level RECURSIVE declaration must have a matching definition (SANY error, exit 150)
        if let Some((&nm, _)) = rec_decls.iter().next() {
            return sem_err(format!("RECURSIVE declaration '{}' has no matching definition in module {}", nm, me), None, me);
        }
        // pass 2: resolve names
        for d in info.own_defs.clone() {
            let mut scope: Scope = d.params.iter().map(|p| (p.name, false, None)).collect();
            let body = d.body.get().unwrap();
            self.lab = Default::default();
            if let Err(e) = self.resolve(body, &mut scope, &info) {
                // (a statement that names a part of an ASSUME ... PROVE, `T!1`, cannot be resolved: it is let
                // through as before)
                if !matches!(*e, Fail::Tla(_)) || !contains_ptr(&theorem_defs, d) || !mentions(body, &self.assume_prove) {
                    return Err(e);
                }
                d.body.set(Some(leak(Node::new(d.loc, E::Bool(true)))));
            }
        }
        // (the statement of a theorem is an expression like another to SANY: a name it does not know is an
        // error there too. What is in an ASSUME ... PROVE or in a proof is parsed and dropped.)
        for e in theorems {
            self.lab = Default::default();
            if let Err(x) = self.resolve(e, &mut vec![], &info) {
                if !matches!(*x, Fail::Tla(_)) || !mentions(e, &self.assume_prove) {
                    return Err(x);
                }
            }
        }
        for a in info.assumes.clone() {
            if a.module == me {
                self.lab = Default::default();
                self.resolve(a.e, &mut vec![], &info)?;
            }
        }
        for (u, substs) in resolve_later {
            let mut scope: Scope = u.params.iter().map(|p| (p.name, false, None)).collect();
            self.lab = Default::default();
            for s in substs.iter() {
                if matches!(s.e.e, E::App { .. }) {
                    s.e.op_arg.set(true);
                }
                self.resolve(s.e, &mut scope, &info)?;
            }
        }
        for s in &ast.strings {
            str_id(s);
        }
        Ok(info)
    }

    // anabasis: SANY scope checking for theorem proof bodies (#172).
    fn check_proof_scope(
        &mut self,
        proof: &Proof,
        visible: &HashSet<Name>,
        ps: &mut ProofScope,
        me: Name,
        env: &ProofEnv<'_>,
    ) -> R<()> {
        match proof {
            Proof::Leaf(exprs) => {
                for e in exprs {
                    check_expr_scope(e, visible, &mut ps.local, me)?;
                }
                Ok(())
            }
            Proof::Steps(steps) => {
                let mark = ps.mark();
                for step in steps {
                    match step {
                        ProofStep::Use(exprs) | ProofStep::Witness(exprs) => {
                            for e in exprs {
                                check_expr_scope(e, visible, &mut ps.local, me)?;
                            }
                        }
                        ProofStep::Have(e) => {
                            check_expr_scope(e, visible, &mut ps.local, me)?;
                        }
                        ProofStep::Define(defs) => {
                            for d in defs {
                                match d {
                                    LetDef::Def(dn) => {
                                        if visible.contains(&dn.name) || ps.local.contains(&dn.name) {
                                            return sem_err(format!("Multiply-defined symbol '{}' in module {}", dn.name, me), Some(dn.loc), me);
                                        }
                                        let pmark = ps.local.len();
                                        for p in &dn.params {
                                            if p.name == dn.name {
                                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", p.name, me), Some(dn.loc), me);
                                            }
                                            check_local_bind(p.name, dn.loc, visible, &mut ps.local, me)?;
                                        }
                                        check_expr_scope(&dn.body, visible, &mut ps.local, me)?;
                                        ps.local.truncate(pmark);
                                        ps.push_def(dn.name, dn.params.len());
                                    }
                                    LetDef::Inst(inst) => {
                                        if let Some(nm) = inst.name {
                                            if visible.contains(&nm) || ps.local.contains(&nm) {
                                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(inst.loc), me);
                                            }
                                        }
                                        let pmark = ps.local.len();
                                        for p in &inst.params {
                                            if inst.name == Some(p.name) {
                                                return sem_err(format!("Multiply-defined symbol '{}' in module {}", p.name, me), Some(inst.loc), me);
                                            }
                                            check_local_bind(p.name, inst.loc, visible, &mut ps.local, me)?;
                                        }
                                        for (_, se) in &inst.substs {
                                            check_expr_scope(se, visible, &mut ps.local, me)?;
                                        }
                                        ps.local.truncate(pmark);
                                        // Validate WITH substitution targets against the instantiated module's declarations.
                                        let m = match env.inner.get(&inst.module) {
                                            Some(m) => m.clone(),
                                            None => self.load(inst.module, Some(me))?,
                                        };
                                        for (sn, _) in &inst.substs {
                                            if !m.consts.iter().any(|c| c.name == *sn) && !m.vars.iter().any(|v| v.name == *sn) {
                                                return sem_err(format!("Substitution target '{}' is not a CONSTANT or VARIABLE of module {}", sn, inst.module), Some(inst.loc), me);
                                            }
                                        }
                                        if let Some(nm) = inst.name {
                                            ps.push_non_def(nm);
                                        }
                                    }
                                }
                            }
                        }
                        ProofStep::Take(bounds, loc) => {
                            for b in bounds {
                                if let Some(s) = &b.set {
                                    check_expr_scope(s, visible, &mut ps.local, me)?;
                                }
                            }
                            let bmark = ps.local.len();
                            for b in bounds {
                                check_bound_vars(b, *loc, visible, &mut ps.local, me)?;
                            }
                            let added: Vec<Name> = ps.local[bmark..].to_vec();
                            ps.local_non_def.extend(added);
                        }
                        ProofStep::Pick { bounds, body, proof, loc } => {
                            for b in bounds {
                                if let Some(s) = &b.set {
                                    check_expr_scope(s, visible, &mut ps.local, me)?;
                                }
                            }
                            let pmark = ps.local.len();
                            for b in bounds {
                                check_bound_vars(b, *loc, visible, &mut ps.local, me)?;
                            }
                            check_expr_scope(body, visible, &mut ps.local, me)?;
                            // In TLA+ proofs, PICK's subproof proves `\E x \in S : P(x)` (so `x` is
                            // not in scope in PICK's own subproof) and then `x` stays in scope for
                            // subsequent steps of the enclosing proof block.
                            let picked: Vec<Name> = ps.local.drain(pmark..).collect();
                            if let Some(p) = proof {
                                self.check_proof_scope(p, visible, ps, me, env)?;
                            }
                            for nm in picked {
                                ps.push_non_def(nm);
                            }
                        }
                        ProofStep::Case(e, proof) | ProofStep::Claim(e, proof) => {
                            check_expr_scope(e, visible, &mut ps.local, me)?;
                            if let Some(p) = proof {
                                self.check_proof_scope(p, visible, ps, me, env)?;
                            }
                        }
                        ProofStep::AssumeProve { e, proof } => {
                            check_expr_scope(e, visible, &mut ps.local, me)?;
                            if let Some(p) = proof {
                                let pmark = ps.mark();
                                if let E::AssumeProve(items, _) = &e.e {
                                    for item in items {
                                        if let AssumeItem::New(nm, _) = item {
                                            ps.push_non_def(*nm);
                                        }
                                    }
                                }
                                self.check_proof_scope(p, visible, ps, me, env)?;
                                ps.truncate(pmark);
                            }
                        }
                        ProofStep::Suffices { e, proof } => {
                            check_expr_scope(e, visible, &mut ps.local, me)?;
                            // SUFFICES ASSUME NEW x PROVE P: `x` is not in scope in SUFFICES' own
                            // subproof, and enters scope for subsequent sibling steps.
                            if let Some(p) = proof {
                                self.check_proof_scope(p, visible, ps, me, env)?;
                            }
                            if let E::AssumeProve(items, _) = &e.e {
                                for item in items {
                                    if let AssumeItem::New(nm, _) = item {
                                        ps.push_non_def(*nm);
                                    }
                                }
                            }
                        }
                        ProofStep::Instance(inst) => {
                            for (_, se) in &inst.substs {
                                check_expr_scope(se, visible, &mut ps.local, me)?;
                            }
                            let m = match env.inner.get(&inst.module) {
                                Some(m) => m.clone(),
                                None => self.load(inst.module, Some(me))?,
                            };
                            for (sn, _) in &inst.substs {
                                if !m.consts.iter().any(|c| c.name == *sn) && !m.vars.iter().any(|v| v.name == *sn) {
                                    return sem_err(format!("Substitution target '{}' is not a CONSTANT or VARIABLE of module {}", sn, inst.module), Some(inst.loc), me);
                                }
                            }
                            // Match module-level unnamed INSTANCE rules: reject collisions with
                            // declarations, RECURSIVE, named INSTANCE prefixes, proof non-def bindings,
                            // different-origin facts, or different-arity operators; allow re-importing
                            // same-arity operators (e.g. shared EXTENDS Naturals) and same-origin theorems.
                            let mut imported_defs: Vec<(Name, usize)> = Vec::new();
                            for (nm, sym) in &m.exports.items {
                                let Sym::Def(sd) = sym else { continue };
                                if env.own_decls.contains(nm)
                                    || env.ext_decls.contains_key(nm)
                                    || env.rec_decls.contains_key(nm)
                                    || env.inst_prefixes.contains(nm)
                                    || ps.local_non_def.contains(nm)
                                {
                                    return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(inst.loc), me);
                                }
                                let incoming_fact = m.exported_facts.get(nm).copied();
                                let existing_fact = ps.fact_origin(*nm).or_else(|| env.facts.get(nm).copied());
                                if (incoming_fact.is_some() || existing_fact.is_some())
                                    && (visible.contains(nm) || ps.local.contains(nm))
                                    && (incoming_fact.is_none() || existing_fact != incoming_fact)
                                {
                                    return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(inst.loc), me);
                                }
                                let prev_arity = ps.def_arity(*nm).or_else(|| {
                                    match env.info.syms.get(*nm).or_else(|| self.globals.get(*nm)) {
                                        Some(Sym::Def(prev)) => Some(prev.params.len()),
                                        _ => None,
                                    }
                                });
                                if let Some(pa) = prev_arity {
                                    if pa != sd.params.len() {
                                        return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(inst.loc), me);
                                    }
                                }
                                imported_defs.push((*nm, sd.params.len()));
                            }
                            let mut imported_thms: Vec<(Name, Name)> = Vec::new();
                            for &(nm, origin) in &m.exported_theorems {
                                let existing_fact = ps.fact_origin(nm).or_else(|| env.facts.get(&nm).copied());
                                if (visible.contains(&nm) || ps.local.contains(&nm)) && existing_fact != Some(origin) {
                                    return sem_err(format!("Multiply-defined symbol '{}' in module {}", nm, me), Some(inst.loc), me);
                                }
                                imported_thms.push((nm, origin));
                            }
                            for (nm, arity) in imported_defs {
                                ps.push_def(nm, arity);
                            }
                            for (nm, origin) in imported_thms {
                                ps.push_fact(nm, origin);
                            }
                            for (&nm, &origin) in &m.exported_facts {
                                ps.local_facts.push((nm, origin));
                            }
                        }
                        ProofStep::Qed(proof) => {
                            if let Some(p) = proof {
                                self.check_proof_scope(p, visible, ps, me, env)?;
                            }
                        }
                    }
                }
                ps.truncate(mark);
                Ok(())
            }
        }
    }

    fn resolve_bounds(&mut self, bs: &'static [Bound], scope: &mut Scope, m: &ModuleInfo) -> R<()> {
        for b in bs {
            if let Some(s) = &b.set {
                self.resolve(s, scope, m)?;
            }
        }
        Ok(())
    }

    fn resolve(&mut self, n: N, scope: &mut Scope, m: &ModuleInfo) -> R<()> {
        n.module.set(m.name);
        let mark = scope.len();
        // a label names the identifiers bound since the enclosing definition or label (SANY checks this where the
        // label is, so that a selector can supply all of them)
        let mut outer = None;
        for w in &n.wraps {
            if let Wrap::Label(x, ps) = w {
                let bad = if self.lab.1.contains(x) {
                    Some(format!("Duplicate label `{}'.", x))
                } else if let Some(p) = ps.iter().find(|p| !self.lab.0.contains(p)) {
                    Some(format!("Illegal parameter {} of label `{}'.", p, x))
                } else {
                    self.lab.0.iter().find(|b| !ps.contains(b)).map(|b| format!("Label {} must contain formal parameter `{}'.", x, b))
                };
                if let Some(msg) = bad {
                    return sem_err(msg, Some(n.loc), m.name.unwrap());
                }
                self.lab.1.push(*x);
                let o = std::mem::take(&mut self.lab);
                outer.get_or_insert(o);
            }
        }
        let lmark = self.lab.0.len();
        fn push_bound(scope: &mut Scope, b: &Bound) {
            if let Some(ns) = &b.names {
                scope.extend(ns.iter().map(|x| (*x, false, None)));
            } else if let Some(t) = &b.tuple {
                scope.extend(t.iter().map(|x| (*x, false, None)));
            }
        }
        match &n.e {
            E::Num(_) | E::Str(..) | E::Bool(_) | E::At | E::StepRef | E::AssumeProve(..) => {}
            E::App { name: nm, args, sel, r, .. } => {
                let l = n.loc;
                let me = m.name.unwrap();
                if let Some(at) = scope.iter().rposition(|e| e.0 == *nm) {
                    // (a later definition of the LET being read, and not declared RECURSIVE)
                    if self.hidden.contains(&at) {
                        return sem_err(format!("Unknown operator: `{}'.", nm), Some(name_loc(l, *nm)), me);
                    }
                    let e = &mut scope[at];
                    if sel.as_ref().map_or(false, |s| s.iter().any(|p| !matches!(p.k, SelK::Name(_)))) {
                        return sem_err(format!("Cannot take subexpression of `{}'.", nm), Some(l), me);
                    }
                    e.1 = true;
                    r.set(Res::Local);
                    if e.2.is_some() {
                        n.ld.set(e.2);
                    }
                } else {
                    // the shortest prefix A!B that is a symbol; what follows it selects a subexpression
                    let find = |x: Name| m.syms.get(x).or_else(|| self.globals.get(x));
                    let mut found = (find(*nm), &[][..], args.len());
                    if let Some(parts) = sel {
                        let mut pre = String::new();
                        let mut given = 0;
                        for (i, p) in parts.iter().enumerate() {
                            let SelK::Name(x) = p.k else { break };
                            pre = if i == 0 { x.to_string() } else { format!("{}!{}", pre, x) };
                            given += p.nargs;
                            if let Some(s) = find(name(&pre)) {
                                found = (Some(s), &parts[i + 1..], given);
                                break;
                            }
                        }
                    }
                    // a name of this module, used before the module has it
                    let own = match (found.0, sel) {
                        (Some(_), Some(parts)) => name(&parts[..parts.len() - found.1.len()].iter().map(|p| match p.k { SelK::Name(x) => x.to_string(), _ => String::new() }).collect::<Vec<_>>().join("!")),
                        _ => *nm,
                    };
                    if found.0.is_some() && m.usable.get(&own).is_some_and(|at| (l[0], l[1]) <= *at) {
                        return sem_err(format!("Unknown operator: `{}'.", own), Some(name_loc(l, own)), me);
                    }
                    let (sym, rest, given) = match found {
                        (Some(s), rest, given) => (s, rest, given),
                        // (a prefix minus without Integers: SANY reports the symbol, then its use)
                        _ if name_str(*nm).as_ref() == "-." && args.len() == 1 => {
                            let at = |c: u32| format!("line {}, col {} to line {}, col {} of module {}", l[0], l[1], if c == l[1] { l[0] } else { l[2] }, c, me);
                            return sem_err(
                                format!(
                                    "Semantic errors:\n\n*** Errors: 2\n\n{}\n\nCould not find declaration or definition of symbol '-.'.\n\n\n{}\n\nCouldn't resolve prefix operator symbol `-.'.\n\n",
                                    at(l[1]),
                                    at(l[3])
                                ),
                                Some(l),
                                me,
                            );
                        }
                        _ => return sem_err(format!("Unknown operator: `{}'.", nm), Some(name_loc(l, *nm)), me),
                    };
                    let (want, base) = match sym {
                        Sym::Decl(d) => {
                            r.set(Res::Decl(d));
                            (if d.is_var { 0 } else { d.arity }, None)
                        }
                        Sym::Def(d) => {
                            r.set(Res::Def(d));
                            (d.resolved().params.len(), Some(d))
                        }
                    };
                    // arity check (a bare operator name is fine where an operator argument is expected)
                    let exact = !(args.is_empty() && n.op_arg.get());
                    if given != want && exact {
                        // (SANY points at the arguments, when there are some)
                        let from = if !args.is_empty() && sel.is_none() { l[1] + name_str(*nm).chars().count() as u32 } else { l[1] };
                        return sem_err(
                            format!("line {}, col {} to line {}, col {} of module {}\n\nThe operator {} requires {} arguments.", l[0], from, l[2], l[3], me, nm, want),
                            Some(l),
                            me,
                        );
                    }
                    if !rest.is_empty() {
                        let full = name(&sel_text(sel.as_ref().unwrap()));
                        match base.map_or_else(|| Err(format!("Cannot take subexpression of `{}'.", nm)), |d| sub_def(full, d, rest, exact)) {
                            Ok(d) => r.set(Res::Def(d)),
                            Err(e) => return sem_err(format!("line {}, col {} to line {}, col {} of module {}\n\n{}", l[0], l[1], l[2], l[3], me, e), Some(l), me),
                        }
                    }
                }
                for a in args {
                    if let E::App { args: aa, .. } = &a.e {
                        if aa.is_empty() {
                            a.op_arg.set(true);
                        }
                    }
                    self.resolve(a, scope, m)?;
                }
            }
            E::Quant { bounds, body, .. } => {
                self.resolve_bounds(bounds, scope, m)?;
                for b in bounds {
                    push_bound(scope, b);
                }
                self.lab.0.extend(scope[mark..].iter().map(|e| e.0));
                self.resolve(body, scope, m)?;
            }
            E::SetMap { e, bounds } => {
                self.resolve_bounds(bounds, scope, m)?;
                for b in bounds {
                    push_bound(scope, b);
                }
                self.lab.0.extend(scope[mark..].iter().map(|e| e.0));
                self.resolve(e, scope, m)?;
            }
            E::FnDef { bounds, body, recname, is_rec } => {
                self.resolve_bounds(bounds, scope, m)?;
                for b in bounds {
                    push_bound(scope, b);
                }
                self.lab.0.extend(scope[mark..].iter().map(|e| e.0));
                if let Some(rn) = recname {
                    scope.push((*rn, false, Some(LocalDef::Fn)));
                }
                self.resolve(body, scope, m)?;
                if let Some(rn) = recname {
                    // the innermost entry with that name within this frame
                    let used = scope[mark..].iter().rev().find(|e| e.0 == *rn).map_or(false, |e| e.1);
                    is_rec.set(used);
                }
            }
            E::Choose { bound, body } => {
                if let Some(s) = &bound.set {
                    self.resolve(s, scope, m)?;
                }
                push_bound(scope, bound);
                self.lab.0.extend(scope[mark..].iter().map(|e| e.0));
                self.resolve(body, scope, m)?;
            }
            E::SetFilter { bound, pred } => {
                if let Some(s) = &bound.set {
                    self.resolve(s, scope, m)?;
                }
                push_bound(scope, bound);
                self.lab.0.extend(scope[mark..].iter().map(|e| e.0));
                self.resolve(pred, scope, m)?;
            }
            E::TQuant { names, body } => {
                scope.extend(names.iter().map(|x| (*x, false, None)));
                self.lab.0.extend(scope[mark..].iter().map(|e| e.0));
                self.resolve(body, scope, m)?;
            }
            E::Lambda { params, body } => {
                scope.extend(params.iter().map(|p| (p.name, false, None)));
                self.lab.0.extend(scope[mark..].iter().map(|e| e.0));
                self.resolve(body, scope, m)?;
            }
            E::Let { defs, body } => {
                let mut names: Vec<Name> = vec![];
                for d in defs.iter() {
                    match d {
                        LetDef::Def(d) => names.push(d.name),
                        LetDef::Inst(d) => {
                            if d.inst_defs.get().is_none() {
                                let im = self.load(d.module, m.name)?;
                                let mut substs = vec![];
                                for c in im.consts.iter().chain(im.vars.iter()) {
                                    let e: N = match d.substs.iter().find(|x| x.0 == c.name) {
                                        Some(x) => &x.1,
                                        None => leak(Node::new(d.loc, E::App { name: c.name, args: vec![], sel: None, r: Cell::new(Res::None) })),
                                    };
                                    substs.push(InstSubst { name: c.name, e });
                                }
                                let substs = Rc::new(substs);
                                let mut idefs: Vec<&'static Def> = vec![];
                                let prefix = d.name.map(|x| name_str(x).to_string()).unwrap_or_else(|| "null".into());
                                for (nm, sym) in &im.exports.items {
                                    if let Sym::Def(sd) = sym {
                                        let mut params = d.params.clone();
                                        params.extend(sd.params.iter().cloned());
                                        let mut def = Def::new(name(&format!("{}!{}", prefix, nm)), params, None, m.name.unwrap(), sd.loc);
                                        def.head = d.head;
                                        def.inst = Some(Inst { orig: sd, loc: d.loc, substs: substs.clone(), nparams: d.params.len(), env_cache: RefCell::new(None) });
                                        idefs.push(leak(def));
                                    }
                                }
                                let _ = d.inst_substs.set(substs);
                                let _ = d.inst_defs.set(idefs);
                            }
                            for x in d.inst_defs.get().unwrap() {
                                names.push(x.name);
                            }
                        }
                    }
                }
                let let_start = scope.len();
                scope.extend(names.iter().map(|x| (*x, false, None)));
                for d in defs.iter() {
                    if let LetDef::Def(d) = d {
                        if d.params.is_empty() {
                            if let Some(e) = scope[let_start..].iter_mut().rev().find(|e| e.0 == d.name) {
                                e.2 = Some(LocalDef::Let(d));
                            }
                        }
                    }
                }
                let s = scope.len();
                // A definition of a LET sees the ones before it, and of itself and the later ones those
                // that a RECURSIVE before it declares: the rest are hidden while it is read.
                let names_of = |d: &'static LetDef| -> Vec<Name> {
                    match d {
                        LetDef::Def(d) => vec![d.name],
                        LetDef::Inst(d) => d.inst_defs.get().unwrap().iter().map(|x| x.name).collect(),
                    }
                };
                let hidden0 = self.hidden.len();
                for (i, d) in defs.iter().enumerate() {
                    let from = match d {
                        LetDef::Def(d) => (d.loc[0], d.loc[1]),
                        LetDef::Inst(d) => (d.loc[0], d.loc[1]),
                    };
                    for later in &defs[i..] {
                        if matches!(later, LetDef::Def(x) if x.rec.is_some_and(|at| at < from)) {
                            continue;
                        }
                        for nm in names_of(later) {
                            if let Some(at) = scope[let_start..s].iter().rposition(|e| e.0 == nm) {
                                self.hidden.push(let_start + at);
                            }
                        }
                    }
                    match d {
                        LetDef::Inst(d) => {
                            scope.extend(d.params.iter().map(|p| (p.name, false, None)));
                            for x in d.inst_substs.get().unwrap().iter() {
                                if matches!(x.e.e, E::App { .. }) {
                                    x.e.op_arg.set(true);
                                }
                                self.resolve(x.e, scope, m)?;
                            }
                            scope.truncate(s);
                        }
                        LetDef::Def(d) => {
                            scope.extend(d.params.iter().map(|p| (p.name, false, None)));
                            let o = std::mem::take(&mut self.lab);
                            self.resolve(&d.body, scope, m)?;
                            self.lab = o;
                            // keep `used` marks of outer names; drop the parameter frame
                            scope.truncate(s);
                        }
                    }
                    self.hidden.truncate(hidden0);
                }
                self.resolve(body, scope, m)?;
            }
            E::Case { arms, other } => {
                for (c, e) in arms {
                    self.resolve(c, scope, m)?;
                    self.resolve(e, scope, m)?;
                }
                if let Some(o) = other {
                    self.resolve(o, scope, m)?;
                }
            }
            E::Rec(fields, _) | E::RecSet(fields) => {
                for (_, e) in fields {
                    self.resolve(e, scope, m)?;
                }
            }
            E::Except { base, updates } => {
                self.resolve(base, scope, m)?;
                for (path, val) in updates {
                    for p in path {
                        self.resolve(p, scope, m)?;
                    }
                    self.resolve(val, scope, m)?;
                }
            }
            E::FnApp { f, args } => {
                self.resolve(f, scope, m)?;
                for a in args {
                    self.resolve(a, scope, m)?;
                }
            }
            E::Dot { e, .. } => self.resolve(e, scope, m)?,
            E::Op(_, a) => {
                for x in a {
                    self.resolve(x, scope, m)?;
                }
            }
        }
        scope.truncate(mark);
        match outer {
            Some(o) => self.lab = o,
            None => self.lab.0.truncate(lmark),
        }
        Ok(())
    }
}

// ---- labels and subexpression selectors (TLA+ version 2; SANY's Generator.selectorToNode) ----

fn sel_text(parts: &[Sel]) -> String {
    let part = |p: &Sel| match p.k {
        SelK::Name(x) => x.to_string(),
        SelK::Num(k) => k.to_string(),
        SelK::Left => "<<".into(),
        SelK::Right => ">>".into(),
        SelK::At => "@".into(),
        SelK::Colon => ":".into(),
        SelK::Args => "(...)".into(),
    };
    parts.iter().map(part).collect::<Vec<_>>().join("!")
}

/// The label `x` of the expression at `at` (a node and how many of its `wraps` are behind us): labels inside another
/// label or inside a LET definition belong to that one. The LETs passed on the way are added to `lets`.
fn find_label(at: (N, usize), x: Name, lets: &mut Vec<&'static [LetDef]>) -> Option<(N, usize)> {
    let (n, depth) = at;
    for (i, w) in n.wraps.iter().enumerate().skip(depth) {
        if let Wrap::Label(l, _) = w {
            return if *l == x { Some((n, i + 1)) } else { None };
        }
    }
    if let E::Let { defs, body } = &n.e {
        lets.push(defs);
        let r = find_label((body, 0), x, lets);
        if r.is_none() {
            lets.pop();
        }
        return r;
    }
    let mut r = None;
    for_children(n, &mut |c| {
        if r.is_none() {
            r = find_label((c, 0), x, lets);
        }
    });
    r
}

/// The definition that `d!parts` denotes: its parameters are those of `d`, then the identifiers bound on the way to
/// the subexpression (label parameters, `!(args)`, `!@`), then those of a LET definition named last; its body is the
/// subexpression inside the LETs it is in. With `exact`, every part must come with the arguments it binds.
fn sub_def(full: Name, d: &'static Def, parts: &'static [Sel], exact: bool) -> Result<&'static Def, String> {
    if let Some(inst) = &d.inst {
        let o = sub_def(full, inst.orig, parts, exact)?;
        let mut def = Def::new(full, [&d.params[..inst.nparams], &o.params[..]].concat(), None, d.module, d.loc);
        def.head = d.head;
        def.inst = Some(Inst { orig: o, loc: inst.loc, substs: inst.substs.clone(), nparams: inst.nparams, env_cache: RefCell::new(None) });
        return Ok(leak(def));
    }
    let Some(body) = d.body.get() else { return Err(format!("Cannot take subexpression of `{}'.", d.name)) };
    #[derive(PartialEq)]
    enum Prev {
        Def,
        Label,
        Sub,
    }
    let text = |p: &Sel| sel_text(std::slice::from_ref(p));
    // SANY's ArgNum: which of `arity` operands the selector names
    let arg = |p: &Sel, arity: usize| match p.k {
        SelK::Num(k) if k >= 1 && k as usize <= arity => Ok(k as usize - 1),
        SelK::Left if arity > 0 => Ok(0),
        SelK::Right if arity == 2 => Ok(1),
        _ => Err(format!("Nonexistent operand specified by `{}'.", text(p))),
    };
    let binds = |p: &Sel, names: &[Name], params: &mut Vec<Param>| {
        if exact && p.nargs != names.len() {
            return Err(format!("`{}' used with {} argument(s) where {} identifier(s) are bound.", text(p), p.nargs, names.len()));
        }
        params.extend(names.iter().map(|x| Param { name: *x, arity: 0 }));
        Ok(())
    };
    let unsupported = |what: &str| Err(format!("Subexpression selectors are not supported for {}.", what));
    let mut params = d.params.clone();
    let mut lets: Vec<&'static [LetDef]> = vec![];
    let mut cur: (N, usize) = (body, 0);
    let mut prev = Prev::Def;
    let mut i = 0;
    while i < parts.len() {
        let p = &parts[i];
        let (n, mut depth) = cur;
        i += 1;
        match p.k {
            SelK::Name(x) if prev != Prev::Sub => {
                cur = find_label(cur, x, &mut lets).ok_or_else(|| format!("Cannot find label `{}'.", x))?;
                if let Wrap::Label(_, ps) = &cur.0.wraps[cur.1 - 1] {
                    binds(p, ps, &mut params)?;
                }
                prev = Prev::Label;
                continue;
            }
            SelK::Name(x) => {
                let defs = match &n.e {
                    E::Let { defs, .. } if !n.wraps[depth..].iter().any(|w| matches!(w, Wrap::Bullet(..))) => *defs,
                    _ => return Err("A name selector here must be from a LET clause.".into()),
                };
                let ld = defs.iter().find_map(|ld| match ld {
                    LetDef::Def(ld) if ld.name == x => Some(ld),
                    _ => None,
                });
                let Some(ld) = ld else { return Err(format!("Unknown operator: `{}'.", x)) };
                if exact && p.nargs != ld.params.len() {
                    return Err(format!("The operator {} requires {} arguments.", x, ld.params.len()));
                }
                lets.push(defs);
                params.extend(ld.params.iter().cloned());
                cur = (&ld.body, 0);
                prev = Prev::Def;
                continue;
            }
            SelK::Colon => {
                let named_next = matches!(parts.get(i), Some(Sel { k: SelK::Name(_), .. }));
                if prev == Prev::Sub || !(named_next || (i == parts.len() && prev == Prev::Def)) {
                    return Err("`!:' can be used only after a name and either at the end after an operator name or before an operator name.".into());
                }
                prev = Prev::Sub;
                continue;
            }
            _ => {}
        }
        prev = Prev::Sub;
        while let Some(Wrap::Label(..)) = n.wraps.get(depth) {
            depth += 1;
        }
        if depth < n.wraps.len() {
            // a junction list with one item
            arg(p, 1)?;
            cur = (n, depth + 1);
            continue;
        }
        let binder = matches!(p.k, SelK::Args | SelK::At);
        // quantifier-like constructs: `!(args)` and `!@` go to the body, a number to the set of a bound
        let bounds = |bs: &'static [Bound], body: N, params: &mut Vec<Param>| -> Result<N, String> {
            if binder {
                let names: Vec<Name> = bs.iter().flat_map(|b| b.names.iter().chain(b.tuple.iter()).flatten().copied()).collect();
                binds(p, &names, params)?;
                return Ok(body);
            }
            let sets: Vec<N> = bs.iter().filter_map(|b| b.set.as_deref()).collect();
            Ok(sets[arg(p, sets.len())?])
        };
        let next: N = match &n.e {
            E::Let { defs, body } => {
                if arg(p, 1).is_err() {
                    return Err("A LET/IN expression has only one operand.".into());
                }
                lets.push(defs);
                body
            }
            E::Op(K::And | K::Or, a) if a.len() > 2 && !n.junction => match arg(p, 2)? {
                // a /\ b /\ c is (a /\ b) /\ c, kept here as one node
                0 => return unsupported("the left operand of a chain of infix /\\ or \\/"),
                _ => &a[a.len() - 1],
            },
            E::App { args: a, .. } | E::Op(_, a) => &a[arg(p, a.len())?],
            E::FnApp { f, args } => match arg(p, 2)? {
                0 => f,
                _ if args.len() == 1 => &args[0],
                _ => return unsupported("the argument of a function applied to several arguments"),
            },
            E::Dot { e, field } => match arg(p, 2)? {
                0 => e,
                _ => leak(Node::new(n.loc, E::Str(str_of(*field), Cell::new(Some(*field))))),
            },
            E::Rec(fs, _) | E::RecSet(fs) => &fs[arg(p, fs.len())?].1,
            E::Except { base, updates } => match arg(p, 1 + updates.len())? {
                0 => base,
                _ => return Err("Selecting subexpression of an EXCEPT not yet implemented.".into()),
            },
            E::Case { arms, other } => {
                let Some(p2) = parts.get(i) else { return Err("Subexpression of CASE must have form !i!j.".into()) };
                i += 1;
                let k = arg(p, arms.len() + other.is_some() as usize)?;
                let which = arg(p2, 2).map_err(|_| "Second selector for CASE subexpression must specify one of two operands.".to_string())?;
                match (arms.get(k), which, other) {
                    (Some(a), 0, _) => &a.0,
                    (Some(a), _, _) => &a.1,
                    (None, 1, Some(o)) => o,
                    _ => return Err("Selecting OTHER in a CASE statement.".into()),
                }
            }
            E::FnDef { is_rec, .. } if binder && is_rec.get() => return unsupported("the body of a recursive function definition"),
            E::Quant { bounds: bs, body, .. } | E::SetMap { e: body, bounds: bs } | E::FnDef { bounds: bs, body, .. } => bounds(bs, body, &mut params)?,
            E::Choose { bound, body } | E::SetFilter { bound, pred: body } => bounds(std::slice::from_ref(bound), body, &mut params)?,
            E::TQuant { names, body } if binder => {
                binds(p, names, &mut params)?;
                body
            }
            E::Lambda { params: ps, body } if binder => {
                binds(p, &ps.iter().map(|x| x.name).collect::<Vec<_>>(), &mut params)?;
                body
            }
            E::TQuant { .. } | E::Lambda { .. } => return Err(arg(p, 0).unwrap_err()),
            _ => return Err("Selecting subexpression of expression that has none.".into()),
        };
        cur = (next, 0);
    }
    let mut e = cur.0;
    if matches!(e.e, E::AssumeProve(..) | E::StepRef) {
        return Err("ASSUME/PROVE used where an expression is required.".into());
    }
    let module = e.module.get().or(Some(d.module));
    for defs in lets.into_iter().rev() {
        e = leak(Node::new(e.loc, E::Let { defs, body: e }));
        e.module.set(module);
    }
    Ok(leak(Def::new(full, params, Some(e), d.module, d.loc)))
}

// ---- expression levels: 0 constant, 1 state, 2 action, 3 temporal ----
pub fn level_of(n: N) -> i8 {
    let c = n.lvl.get();
    if c >= 0 {
        return c;
    }
    let mut l: i8 = 0;
    let early = EARLY.get();
    macro_rules! up {
        ($x:expr) => {{
            let v = level_of($x);
            if v > l {
                l = v;
            }
        }};
    }
    match &n.e {
        E::Num(_) | E::Str(..) | E::Bool(_) | E::At | E::StepRef | E::AssumeProve(..) => {}
        E::App { args, r, .. } => {
            match r.get() {
                Res::Decl(d) => {
                    if d.is_var {
                        l = 1;
                    } else if let Some(s) = d.subst.get() {
                        l = def_level(s);
                    }
                }
                Res::Def(d) => l = def_level(d),
                _ => {}
            }
            for (i, a) in args.iter().enumerate() {
                // an action argument that the operator only uses under ENABLED contributes state level
                let only_enabled = level_of(a) == 2 && l < 2 && matches!(r.get(), Res::Def(d) if param_only_enabled(d, i));
                if only_enabled {
                    if l < 1 {
                        l = 1;
                    }
                } else {
                    up!(a);
                }
            }
        }
        E::Op(k, a) => match k {
            K::Prime | K::Unchanged | K::BoxAct | K::AngleAct | K::Cdot => l = 2,
            K::Enabled => l = 1,
            K::Always | K::Eventually | K::LeadsTo | K::Guarantee | K::Wf | K::Sf => l = 3,
            _ => {
                for x in a {
                    up!(x);
                }
            }
        },
        E::TQuant { .. } => l = 3,
        E::Quant { bounds, body, .. } | E::FnDef { bounds, body, .. } => {
            for b in bounds {
                if let Some(s) = &b.set {
                    up!(s);
                }
            }
            up!(body);
        }
        E::SetMap { e, bounds } => {
            for b in bounds {
                if let Some(s) = &b.set {
                    up!(s);
                }
            }
            up!(e);
        }
        E::Choose { bound, body } => {
            if let Some(s) = &bound.set {
                up!(s);
            }
            up!(body);
        }
        E::SetFilter { bound, pred } => {
            if let Some(s) = &bound.set {
                up!(s);
            }
            up!(pred);
        }
        E::Lambda { body, .. } => up!(body),
        E::Let { defs, body } => {
            for d in defs.iter() {
                if let LetDef::Def(d) = d {
                    up!(&d.body);
                }
            }
            up!(body);
        }
        E::Case { arms, other } => {
            for (c, e) in arms {
                up!(c);
                up!(e);
            }
            if let Some(o) = other {
                up!(o);
            }
        }
        E::Rec(f, _) | E::RecSet(f) => {
            for (_, e) in f {
                up!(e);
            }
        }
        E::Except { base, updates } => {
            up!(base);
            for (path, val) in updates {
                for p in path {
                    up!(p);
                }
                up!(val);
            }
        }
        E::FnApp { f, args } => {
            up!(f);
            for a in args {
                up!(a);
            }
        }
        E::Dot { e, .. } => up!(e),
    }
    // (a level that counts a definition of a cycle still open is not kept: it may be too low)
    if EARLY.get() == early {
        n.lvl.set(l);
    }
    l
}

/// Is `d` a constant as TLC takes one, which it evaluates once: of constant level and reaching no
/// operator that TLC gives the level of a state (TLCGet, Trace, ...: `compile::reads_tlc_state`)? What
/// such an operator reads changes during the search, and the value of a definition that reaches one
/// may hold the part that reads it, to be evaluated later (a lazy filter): kept, it would answer in
/// every state with what it read in the first. This is the one test of every value kept as a constant:
/// that of a definition (`Def::cache`) and, through `closed` and `let_closed`, that of a LET
/// definition and the set on the right of `\in`.
pub fn def_constant(d: &'static Def) -> bool {
    let d = d.resolved();
    if d.constant.get() < 0 {
        let c = def_level(d) == 0 && !d.body.get().is_some_and(|b| crate::compile::reads_tlc_state(b, &None));
        d.constant.set(c as i8);
    }
    d.constant.get() == 1
}

thread_local! {
    /// The definitions whose level is being computed, with the level found for each so far: those
    /// still open, and above each of them those that are done but belong to its cycle.
    static OPEN: RefCell<Vec<(&'static Def, i8)>> = const { RefCell::new(Vec::new()) };
    /// The lowest place in `OPEN` that the definition being computed has reached.
    static LOW: Cell<usize> = const { Cell::new(usize::MAX) };
    /// How many levels were handed out before they were final.
    static EARLY: Cell<u32> = const { Cell::new(0) };
}

/// The level of a definition. Definitions that reach one another (RECURSIVE) all have the level of the
/// highest of them, whichever is asked first: one met while it is still open counts for what is known of
/// it, and gets its level when the first of its cycle is done.
pub fn def_level(d: &'static Def) -> i8 {
    if let Some(o) = d.over.get() {
        return def_level(o);
    }
    if d.level.get() >= 0 {
        return d.level.get();
    }
    if let Some((k, l)) = OPEN.with(|o| o.borrow().iter().enumerate().find(|(_, e)| std::ptr::eq(e.0, d)).map(|(k, e)| (k, e.1))) {
        LOW.set(LOW.get().min(k));
        EARLY.set(EARLY.get() + 1);
        return l;
    }
    let me = OPEN.with(|o| {
        o.borrow_mut().push((d, 0));
        o.borrow().len() - 1
    });
    let below = LOW.replace(usize::MAX);
    let mut l = 0;
    if let Some(inst) = &d.inst {
        l = def_level(inst.orig);
        let refs = decl_refs(inst.orig);
        let refs = refs.borrow().clone();
        for s in inst.substs.iter() {
            if refs.contains(&s.name) {
                l = l.max(level_of(s.e));
            }
        }
    } else if let Some(b) = d.body.get() {
        l = level_of(b);
    }
    let low = LOW.get();
    LOW.set(low.min(below));
    if low < me {
        // in the cycle of a definition that is still open
        OPEN.with(|o| o.borrow_mut()[me].1 = l);
        EARLY.set(EARLY.get() + 1);
        return l;
    }
    LOW.set(below);
    OPEN.with(|o| {
        for (x, _) in o.borrow_mut().drain(me..) {
            x.level.set(l);
        }
    });
    l
}

type Refs = Rc<RefCell<HashSet<Name>>>;

/// Names of CONSTANT/VARIABLE declarations a definition (transitively) depends on.
pub fn decl_refs(d: &'static Def) -> Refs {
    def_refs(d, &mut Vec::new()).0
}

/// The names found for `d` so far, and the lowest place in `open` that it reaches (`usize::MAX`: none).
/// `open` has the definitions whose names are not complete. As in `def_level`, those that reach one
/// another (RECURSIVE) stay there until the first of their cycle is done, and then get its names.
fn def_refs(d: &'static Def, open: &mut Vec<&'static Def>) -> (Refs, usize) {
    if let Some(r) = d.refs.borrow().as_ref() {
        return r.clone();
    }
    let (out, me) = (Refs::default(), open.len());
    *d.refs.borrow_mut() = Some((out.clone(), me));
    open.push(d);
    let mut low = me;
    if let Some(inst) = &d.inst {
        let inner = decl_refs(inst.orig).borrow().clone();
        for s in inst.substs.iter() {
            if inner.contains(&s.name) {
                collect_refs(s.e, &out, open, &mut low);
            }
        }
    } else if let Some(b) = d.body.get() {
        collect_refs(b, &out, open, &mut low);
    }
    if low == me {
        low = usize::MAX;
        for x in open.drain(me..) {
            *x.refs.borrow_mut() = Some((out.clone(), low));
        }
    }
    (out, low)
}

fn collect_refs(n: N, out: &Refs, open: &mut Vec<&'static Def>, low: &mut usize) {
    if let E::App { r, .. } = &n.e {
        match r.get() {
            Res::Def(d) => {
                let (inner, reached) = def_refs(d, open);
                *low = reached.min(*low);
                if !Rc::ptr_eq(&inner, out) {
                    let items: Vec<Name> = inner.borrow().iter().copied().collect();
                    out.borrow_mut().extend(items);
                }
            }
            Res::Decl(d) => {
                out.borrow_mut().insert(d.name);
            }
            _ => {}
        }
    }
    for_children(n, &mut |c| collect_refs(c, out, open, low));
}

/// Does `n` use one of `names`, alone or in a path (`T!1`, `I!T!2`)?
fn mentions(n: N, names: &HashSet<Name>) -> bool {
    if let E::App { name, sel, .. } = &n.e {
        if names.contains(name) || sel.iter().flatten().any(|s| matches!(s.k, SelK::Name(x) if names.contains(&x))) {
            return true;
        }
    }
    let mut found = false;
    for_children(n, &mut |c| found = found || mentions(c, names));
    found
}

/// Calls `f` on every direct child expression of `n` (including LET definitions and instance substitutions).
pub fn for_children(n: N, f: &mut dyn FnMut(N)) {
    let bounds = |bs: &'static [Bound], f: &mut dyn FnMut(N)| {
        for b in bs {
            if let Some(s) = &b.set {
                f(s);
            }
        }
    };
    match &n.e {
        E::Num(_) | E::Str(..) | E::Bool(_) | E::At | E::StepRef | E::AssumeProve(..) => {}
        E::App { args, .. } => {
            for a in args {
                f(a);
            }
        }
        E::Op(_, a) => {
            for x in a {
                f(x);
            }
        }
        E::Case { arms, other } => {
            for (c, e) in arms {
                f(c);
                f(e);
            }
            if let Some(o) = other {
                f(o);
            }
        }
        E::Let { defs, body } => {
            for d in defs.iter() {
                match d {
                    LetDef::Def(d) => f(&d.body),
                    LetDef::Inst(d) => match d.inst_substs.get() {
                        Some(ss) => {
                            for s in ss.iter() {
                                f(s.e);
                            }
                        }
                        None => {
                            for s in &d.substs {
                                f(&s.1);
                            }
                        }
                    },
                }
            }
            f(body);
        }
        E::Quant { bounds: bs, body, .. } | E::FnDef { bounds: bs, body, .. } => {
            bounds(bs, f);
            f(body);
        }
        E::SetMap { e, bounds: bs } => {
            f(e);
            bounds(bs, f);
        }
        E::Choose { bound, body } => {
            if let Some(s) = &bound.set {
                f(s);
            }
            f(body);
        }
        E::SetFilter { bound, pred } => {
            if let Some(s) = &bound.set {
                f(s);
            }
            f(pred);
        }
        E::Rec(fs, _) | E::RecSet(fs) => {
            for (_, e) in fs {
                f(e);
            }
        }
        E::Except { base, updates } => {
            f(base);
            for (path, val) in updates {
                for p in path {
                    f(p);
                }
                f(val);
            }
        }
        E::FnApp { f: fun, args } => {
            f(fun);
            for a in args {
                f(a);
            }
        }
        E::Dot { e, .. } => f(e),
        E::Lambda { body, .. } | E::TQuant { body, .. } => f(body),
    }
}

/// Is the parameterless LET definition `d` a closed constant: no state, no free local identifier (parameter,
/// bound variable, outer LET definition) and only operators without side effects? Its value is then the same
/// wherever the LET is evaluated, and the evaluator computes it once.
pub fn let_closed(d: &'static DefNode) -> bool {
    let c = d.closed.get();
    if c >= 0 {
        return c == 1;
    }
    let r = let_free(d, false).is_some();
    d.closed.set(r as i8);
    r
}
fn bound_names(b: &'static Bound, bound: &mut Vec<Name>) {
    if let Some(ns) = &b.names {
        bound.extend(ns.iter().copied());
    }
    if let Some(ns) = &b.tuple {
        bound.extend(ns.iter().copied());
    }
}
/// The walk of `let_free` and `closed`: is `n` fine? `bound` are the names bound inside what is asked
/// about so far, `free` the names from outside met (None: there may be none).
fn free_ok(n: N, bound: &mut Vec<Name>, free: &mut Option<Vec<Name>>) -> bool {
    let mark = bound.len();
    let r = match &n.e {
        E::At | E::StepRef | E::AssumeProve(..) | E::TQuant { .. } => false,
        E::App { name, args, r, .. } => {
            (match r.get() {
                Res::Local if bound.contains(name) => true,
                // (an operator from outside, with arguments: not a value)
                Res::Local => match free {
                    Some(f) if args.is_empty() => {
                        if !f.contains(name) {
                            f.push(*name);
                        }
                        true
                    }
                    _ => false,
                },
                Res::Decl(dc) => !dc.is_var && dc.subst.get().is_none() && dc.arity == 0,
                Res::Def(x) => {
                    let x = x.resolved();
                    if x.inst.is_some() {
                        false
                    } else if x.builtin.get().is_some() {
                        // standard modules whose operators are pure functions of their arguments
                        matches!(&*x.module.to_string(), "Naturals" | "Integers" | "Reals" | "Sequences" | "FiniteSets" | "Bags")
                    } else {
                        // a user constant: evaluated once anyway
                        x.params.is_empty() && def_constant(x)
                    }
                }
                Res::None => false,
            }) && args.iter().all(|a| free_ok(a, bound, free))
        }
        E::Quant { bounds, body, .. } | E::FnDef { bounds, body, .. } => {
            let sets = bounds.iter().all(|b| b.set.as_ref().map_or(false, |s| free_ok(s, bound, free)));
            if let E::FnDef { recname: Some(rn), .. } = &n.e {
                bound.push(*rn);
            }
            for b in bounds {
                bound_names(b, bound);
            }
            sets && free_ok(body, bound, free)
        }
        E::SetMap { e, bounds } => {
            let sets = bounds.iter().all(|b| b.set.as_ref().map_or(false, |s| free_ok(s, bound, free)));
            for b in bounds {
                bound_names(b, bound);
            }
            sets && free_ok(e, bound, free)
        }
        E::Choose { bound: b, body } | E::SetFilter { bound: b, pred: body } => {
            let set = b.set.as_ref().map_or(false, |s| free_ok(s, bound, free));
            bound_names(b, bound);
            set && free_ok(body, bound, free)
        }
        E::Lambda { params, body } => {
            bound.extend(params.iter().map(|p| p.name));
            free_ok(body, bound, free)
        }
        E::Let { defs, body } => {
            let mut all = true;
            for d in defs.iter() {
                match d {
                    LetDef::Inst(_) => all = false,
                    LetDef::Def(d) => {
                        bound.push(d.name); // recursive LET operators refer to themselves
                        let m2 = bound.len();
                        bound.extend(d.params.iter().map(|p| p.name));
                        all = all && free_ok(&d.body, bound, free);
                        bound.truncate(m2);
                    }
                }
            }
            all && free_ok(body, bound, free)
        }
        _ => {
            let mut all = true;
            for_children(n, &mut |c| all = all && free_ok(c, bound, free));
            all
        }
    };
    bound.truncate(mark);
    r
}
/// Is the expression `n` a closed constant, as `let_closed` asks of a LET definition: no state, no name
/// bound around it and only operators without side effects? Its value is then the same wherever and
/// whenever it is evaluated. (Kept on the node.)
pub fn closed(n: N) -> bool {
    let c = n.closed.get();
    if c >= 0 {
        return c >= 1;
    }
    let r = level_of(n) == 0 && free_ok(n, &mut Vec::new(), &mut None);
    n.closed.set(r as i8);
    r
}
/// As `let_closed`, except that with `free` a local identifier from outside the definition (a
/// parameter, a bound variable, an outer LET definition) is allowed: the value of `d` is then a
/// function of their values. Those names, each once, in the order they occur; None when `d` is not such
/// a function (it reads the state, has parameters, or has an operator with an effect).
pub fn let_free(d: &'static DefNode, free: bool) -> Option<Vec<Name>> {
    let mut names = free.then(Vec::new);
    let r = d.params.is_empty() && level_of(&d.body) == 0 && free_ok(&d.body, &mut Vec::new(), &mut names);
    r.then(|| names.unwrap_or_default())
}

/// Can evaluating `n` yield a function constructor directly (through IF/CASE/LET/definitions)? TLC keeps such a
/// function unevaluated when it is immediately applied (f[x]) or is the body of a recursive function.
pub fn tail_fn(n: N) -> bool {
    let c = n.tf.get();
    if c >= 0 {
        return c == 1;
    }
    n.tf.set(0); // recursion guard
    let r = match &n.e {
        E::FnDef { .. } => true,
        E::Op(K::If, a) => tail_fn(&a[1]) || tail_fn(&a[2]),
        E::Case { arms, other } => arms.iter().any(|(_, e)| tail_fn(e)) || other.as_ref().map_or(false, |o| tail_fn(o)),
        E::Let { body, .. } => tail_fn(body),
        E::FnApp { f, .. } => tail_fn(f),
        E::App { args, r, .. } => match r.get() {
            Res::Local => match n.ld.get() {
                Some(LocalDef::Fn) if args.is_empty() => true,
                Some(LocalDef::Let(d)) if args.is_empty() => tail_fn(&d.body),
                _ => false,
            },
            Res::Def(x) => {
                let mut d = x.resolved();
                while let Some(inst) = &d.inst {
                    d = inst.orig.resolved();
                }
                match d.body.get() {
                    Some(b) if d.builtin.get().is_none() => tail_fn(b),
                    _ => false,
                }
            }
            _ => false,
        },
        _ => false,
    };
    n.tf.set(r as i8);
    r
}

/// Does definition `d0` use its i-th parameter only inside ENABLED?
fn param_only_enabled(d0: &'static Def, i: usize) -> bool {
    let mut d = d0.resolved();
    let mut skip = 0;
    while let Some(inst) = &d.inst {
        skip += inst.nparams;
        d = inst.orig.resolved();
    }
    if i < skip {
        return false;
    }
    let i = i - skip;
    let body = match d.body.get() {
        Some(b) if i < d.params.len() => b,
        _ => return false,
    };
    if let Some(Some(v)) = d.enabled_only.borrow().get(i) {
        return *v;
    }
    let pname = d.params[i].name;
    let mut used = false;
    fn walk(x: N, pname: Name, used: &mut bool) -> bool {
        if x.is_k(K::Enabled) {
            *used = true;
            return true;
        }
        if let E::App { name, r, .. } = &x.e {
            if *name == pname && matches!(r.get(), Res::Local) {
                return false;
            }
        }
        let mut ok = true;
        for_children(x, &mut |c| {
            if ok && !walk(c, pname, used) {
                ok = false;
            }
        });
        ok
    }
    let v = walk(body, pname, &mut used) && used;
    let mut c = d.enabled_only.borrow_mut();
    if c.len() <= i {
        c.resize(i + 1, None);
    }
    c[i] = Some(v);
    v
}
