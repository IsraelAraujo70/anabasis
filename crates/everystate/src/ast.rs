//! AST. Modules are parsed into owned trees and then leaked, so that the evaluator can hold
//! `&'static Node` references freely.
use crate::intern::*;
use crate::modules::{Decl, Def};
use std::cell::{Cell, OnceCell};
use std::rc::Rc;

pub type N = &'static Node;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum K {
    And,
    Or,
    Not,
    Imp,
    Eqv,
    Eq,
    Ne,
    In,
    NotIn,
    Subseteq,
    Cup,
    Cap,
    Diff,
    Powerset,
    BigUnion,
    Domain,
    Prime,
    Enabled,
    Unchanged,
    Cross,
    If,
    SetEnum,
    FnSet,
    Tuple,
    BoxAct,
    AngleAct,
    Always,
    Eventually,
    LeadsTo,
    Guarantee,
    Wf,
    Sf,
    Cdot,
}

#[derive(Copy, Clone)]
pub enum Res {
    None,
    Local,
    Decl(&'static Decl),
    Def(&'static Def),
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: Name,
    pub arity: usize,
}

pub struct Bound {
    pub names: Option<Vec<Name>>,
    pub tuple: Option<Vec<Name>>,
    pub set: Option<Box<Node>>,
}

/// One `!`-separated part of a general identifier: `Op(args)`, `!lab(args)`, `!2`, `!<<`, `!>>`, `!@`, `!:`, `!(args)`.
/// The arguments of all parts are in `E::App::args`, in order; `nargs` is how many this part has.
pub struct Sel {
    pub k: SelK,
    pub nargs: usize,
}

#[derive(Copy, Clone)]
pub enum SelK {
    Name(Name),
    Num(i64),
    Left,
    Right,
    At,
    Colon,
    Args,
}

/// What stands in front of an expression without being a node of its own: a label `lab(x, y)::` or the bullet of a
/// junction list with one item. Only subexpression selectors look at them.
pub enum Wrap {
    Label(Name, Vec<Name>),
    Bullet,
}

pub struct DefNode {
    pub name: Name,
    pub params: Vec<Param>,
    pub body: Node,
    pub local: bool,
    pub loc: Loc,
    // anabasis: RECURSIVE forward declarations preceding this definition in a LET block
    pub let_rec: Vec<Param>,
    /// LET definitions: modules::let_closed (-1 not computed) and the value of a closed constant one
    pub closed: Cell<i8>,
    pub cval: std::cell::RefCell<Option<crate::value::Value>>,
}

pub struct InstSubst {
    pub name: Name,
    pub e: N,
    pub arity: usize,
}

pub struct InstNode {
    pub module: Name,
    pub substs: Vec<(Name, Node)>,
    pub local: bool,
    pub name: Option<Name>,
    pub params: Vec<Param>,
    pub loc: Loc,
    // anabasis: RECURSIVE forward declarations preceding this instance in a LET block
    pub let_rec: Vec<Param>,
    // filled in by name resolution when the instance appears in a LET
    pub inst_defs: OnceCell<Vec<&'static Def>>,
    pub inst_substs: OnceCell<Rc<Vec<InstSubst>>>,
}

pub struct RecShape {
    pub names: Rc<Vec<StrId>>,
    pub order: Option<Vec<usize>>,
}

pub enum LetDef {
    Def(DefNode),
    Inst(InstNode),
}

// anabasis: keep ASSUME ... PROVE ... items so SANY scope checking covers theorems
pub enum AssumeItem {
    New(Name, Option<Node>),
    Expr(Node),
}

pub enum E {
    Num(i64),
    Str(Rc<str>, Cell<Option<StrId>>),
    Bool(bool),
    At,
    StepRef,
    AssumeProve(Vec<AssumeItem>, Box<Node>),
    /// `sel` is what the parser saw when the name has a `!`; name resolution turns it into `r`, nothing else reads it.
    App { name: Name, args: Vec<Node>, sel: Option<Vec<Sel>>, r: Cell<Res>, implicit: bool },
    Op(K, Vec<Node>),
    Case { arms: Vec<(Node, Node)>, other: Option<Box<Node>> },
    Let { defs: &'static [LetDef], body: N },
    Quant { forall: bool, bounds: Vec<Bound>, body: Box<Node> },
    Choose { bound: Bound, body: Box<Node> },
    SetFilter { bound: Bound, pred: Box<Node> },
    SetMap { e: Box<Node>, bounds: Vec<Bound> },
    FnDef { bounds: Vec<Bound>, body: Box<Node>, recname: Option<Name>, is_rec: Cell<bool> },
    Rec(Vec<(StrId, Node)>, OnceCell<RecShape>),
    RecSet(Vec<(StrId, Node)>),
    Except { base: Box<Node>, updates: Vec<(Vec<Node>, Node)> },
    FnApp { f: Box<Node>, args: Vec<Node> },
    Dot { e: Box<Node>, field: StrId },
    Lambda { params: Vec<Param>, body: Box<Node> },
    TQuant { names: Vec<Name>, body: Box<Node> },
}

/// What a locally resolved name refers to, when that is a function definition or a zero-argument LET definition.
#[derive(Copy, Clone)]
pub enum LocalDef {
    Fn,                      // the enclosing recursive function itself
    Let(&'static DefNode), // a LET definition without parameters
}

pub struct Node {
    pub loc: Loc,
    pub module: Cell<Option<Name>>,
    pub lvl: Cell<i8>,
    pub tf: Cell<i8>,                    // cache of modules::tail_fn (-1 unknown)
    pub op_arg: Cell<bool>,              // a bare operator name where an operator argument is expected
    pub ld: Cell<Option<LocalDef>>,      // App resolved to a local definition
    pub junction: bool, // a junction list of two or more items
    pub paren: bool,
    pub wraps: Vec<Wrap>, // outermost first
    pub e: E,
}

impl Node {
    pub fn new(loc: Loc, e: E) -> Node {
        Node { loc, module: Cell::new(None), lvl: Cell::new(-1), tf: Cell::new(-1), op_arg: Cell::new(false), ld: Cell::new(None), junction: false, paren: false, wraps: Vec::new(), e }
    }
    pub fn is_k(&self, k: K) -> bool {
        matches!(&self.e, E::Op(k2, _) if *k2 == k)
    }
    pub fn module_str(&self) -> Option<String> {
        self.module.get().map(|m| name_str(m).to_string())
    }
}

// anabasis: keep proof bodies for SANY scope checking (#172)
pub enum Proof {
    Leaf(Vec<Node>),
    Steps(Vec<ProofStep>),
}

pub enum ProofStep {
    Use(Vec<Node>),
    Define(Vec<LetDef>),
    Take(Vec<Bound>, Loc),
    Pick { bounds: Vec<Bound>, body: Node, proof: Option<Proof>, loc: Loc },
    Have(Node),
    Witness(Vec<Node>),
    Case(Node, Option<Proof>),
    Suffices { e: Node, proof: Option<Proof> },
    AssumeProve { e: Node, proof: Option<Proof> },
    Instance(InstNode),
    Claim(Node, Option<Proof>),
    Qed(Option<Proof>),
}

pub enum Unit {
    Variables(Vec<Name>),
    Constants(Vec<Param>),
    // anabasis: keep RECURSIVE names and arities for SANY textual-order scope checking
    Recursive(Vec<Param>),
    Def(DefNode),
    Instance(InstNode),
    Assume { name: Option<Name>, e: Node, loc: Loc, axiom: bool },
    Theorem { name: Option<Name>, e: Node, proof: Option<Proof>, loc: Loc },
    // anabasis: keep top-level USE/HIDE fact expressions for SANY scope checking (#172)
    Use(Vec<Node>),
    Module(ModuleNode),
}

pub struct ModuleNode {
    pub name: Name,
    pub extends: Vec<Name>,
    pub units: Vec<Unit>,
    pub strings: Vec<Rc<str>>,
}
