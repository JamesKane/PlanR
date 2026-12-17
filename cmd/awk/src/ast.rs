//! AST types for `awk`, matching 9front's `awkgram.y`.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

/// A compiled `awk` program.
#[derive(Debug, Clone)]
pub struct Program {
    pub begin: Vec<Stmt>,
    pub rules: Vec<Rule>,
    pub end: Vec<Stmt>,
    pub funcs: BTreeMap<String, FuncDef>,
    pub range_slots: usize,
}

#[derive(Debug, Clone)]
pub struct FuncDef {
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub pat: RulePat,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub enum RulePat {
    Always,
    Expr(Expr),
    Range { start: Expr, end: Expr, slot: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirKind {
    /// `>`
    Trunc,
    /// `>>`
    Append,
    /// `|`
    Pipe,
}

#[derive(Debug, Clone)]
pub struct Redir {
    pub kind: RedirKind,
    pub target: Expr,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Empty,
    Block(Vec<Stmt>),
    Expr(Expr),
    If {
        cond: Expr,
        then_branch: Box<Stmt>,
        else_branch: Option<Box<Stmt>>,
    },
    While {
        cond: Expr,
        body: Box<Stmt>,
    },
    DoWhile {
        body: Box<Stmt>,
        cond: Expr,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        step: Option<Box<Stmt>>,
        body: Box<Stmt>,
    },
    ForIn {
        var: String,
        array: String,
        body: Box<Stmt>,
    },
    Print {
        args: Vec<Expr>,
        redir: Option<Redir>,
    },
    Printf {
        args: Vec<Expr>,
        redir: Option<Redir>,
    },
    Delete {
        array: String,
        indices: Option<Vec<Expr>>,
    },
    Close(Expr),
    Break,
    Continue,
    Next,
    NextFile,
    Exit(Option<Expr>),
    Return(Option<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Lt,
    Le,
    Eq,
    Ne,
    Ge,
    Gt,
    And,
    Or,
    Concat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    Length,
    Sqrt,
    Exp,
    Log,
    Int,
    System,
    Rand,
    Srand,
    Sin,
    Cos,
    Atan2,
    ToUpper,
    ToLower,
    Fflush,
    Utf,
}

#[derive(Debug, Clone)]
pub enum LValue {
    Var(String),
    Field(Box<Expr>),
    ArrayElem { array: String, indices: Vec<Expr> },
}

#[derive(Debug, Clone)]
pub enum GetlineSource {
    Current,
    File(Box<Expr>),
    Pipe(Box<Expr>),
}

#[derive(Debug, Clone)]
pub enum PatternArg {
    /// Compiled from `/re/`.
    Regex(String),
    /// String/number constant expression (still treated as string in `split`).
    StrConst(String),
    /// Runtime expression.
    Dynamic(Box<Expr>),
}

#[derive(Debug, Clone)]
pub enum Expr {
    Num(f64, String),
    Str(String),
    /// Standalone `/re/` expression (equivalent to `$0 ~ /re/`).
    Regex(String),
    Var(String),
    Field(Box<Expr>),
    ArrayElem {
        array: String,
        indices: Vec<Expr>,
    },
    Assign {
        op: AssignOp,
        target: LValue,
        value: Box<Expr>,
    },
    PreInc(LValue),
    PreDec(LValue),
    PostInc(LValue),
    PostDec(LValue),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
    Match {
        negated: bool,
        target: Box<Expr>,
        pattern: PatternArg,
    },
    In {
        indices: Vec<Expr>,
        array: String,
    },
    Getline {
        target: Option<LValue>,
        source: GetlineSource,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
    Builtin {
        kind: Builtin,
        args: Vec<Expr>,
    },
    Sub {
        global: bool,
        pattern: PatternArg,
        repl: Box<Expr>,
        target: Option<LValue>,
    },
    Split {
        text: Box<Expr>,
        array: String,
        sep: Option<PatternArg>,
    },
    MatchFn {
        text: Box<Expr>,
        pattern: PatternArg,
    },
    Substr {
        text: Box<Expr>,
        start: Box<Expr>,
        len: Option<Box<Expr>>,
    },
    Index {
        haystack: Box<Expr>,
        needle: Box<Expr>,
    },
    Sprintf(Vec<Expr>),
}
