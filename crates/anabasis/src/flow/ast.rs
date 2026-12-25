//! The part of TypeScript a flow file may use, as owned data. What is not here
//! cannot be written: `syntax.rs` turns every other form into an error.

/// Where something starts in the file, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct At(pub u32);

/// Why a flow file was refused, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub at: Option<At>,
    pub message: String,
}

pub type Read<T> = Result<T, Refusal>;

pub fn refuse<T>(at: At, message: impl Into<String>) -> Read<T> {
    Err(Refusal {
        at: Some(at),
        message: message.into(),
    })
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub at: At,
    pub kind: ExprKind,
}

#[derive(Debug, Clone)]
pub enum ExprKind {
    Number(i64),
    Text(String),
    Bool(bool),
    Name(String),
    /// `` `a${b}c` ``: one text more than there are values.
    Template(Vec<String>, Vec<Expr>),
    Field(Box<Expr>, String),
    Not(Box<Expr>),
    Minus(Box<Expr>),
    /// `cond ? a : b`
    Choose(Box<Expr>, Box<Expr>, Box<Expr>),
    Binary(Op, Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    List(Vec<Expr>),
    Object(Vec<Prop>),
    Function(Box<Function>),
    Await(Box<Expr>),
}

#[derive(Debug, Clone)]
pub struct Prop {
    pub at: At,
    pub name: String,
    pub value: Expr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    And,
    Or,
    Equal,
    Different,
    Less,
    LessOrEqual,
    More,
    MoreOrEqual,
    Plus,
    Minus,
    Times,
}

#[derive(Debug, Clone)]
pub struct Function {
    pub at: At,
    pub is_async: bool,
    pub params: Vec<Param>,
    pub returns: Option<TypeExpr>,
    pub body: Body,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub at: At,
    pub name: String,
    pub ty: Option<TypeExpr>,
}

#[derive(Debug, Clone)]
pub enum Body {
    Value(Expr),
    Block(Vec<Stmt>),
}

#[derive(Debug, Clone)]
pub struct TypeExpr {
    pub at: At,
    pub kind: TypeKind,
}

#[derive(Debug, Clone)]
pub enum TypeKind {
    Number,
    Boolean,
    Text,
    Nothing,
    Word(String),
    Union(Vec<TypeExpr>),
    /// `Each<typeof rows>`
    Each(String),
    Promise(Box<TypeExpr>),
    Alias(String),
}

#[derive(Debug, Clone)]
pub struct Stmt {
    pub at: At,
    pub kind: StmtKind,
}

#[derive(Debug, Clone)]
pub enum StmtKind {
    Expr(Expr),
    Set(Expr, SetOp, Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    Return(Option<Expr>),
    Let {
        name: String,
        changes: bool,
        ty: Option<TypeExpr>,
        value: Expr,
    },
    Block(Vec<Stmt>),
    /// `throw new Error('why')`, or `throw defer('why')`.
    Throw {
        defer: Option<Expr>,
        why: Option<Expr>,
    },
    /// `for (const row of rows) { ... }`
    Each {
        name: String,
        rows: Expr,
        body: Vec<Stmt>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    To,
    Add,
    Take,
}

/// What may be at the top of the file.
#[derive(Debug, Clone)]
pub enum Item {
    Import { at: At, name: String },
    Const { at: At, name: String, value: Expr },
    Function { name: String, function: Function },
    Type { at: At, name: String, ty: TypeExpr },
    Call(Expr),
}
