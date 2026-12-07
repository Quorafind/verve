//! Abstract syntax tree for GLSL ES 1.00 / 3.00 shaders.

/// Shader pipeline stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderStage {
    Vertex,
    Fragment,
}

/// Resolved or named GLSL type specification.
#[derive(Clone, Debug, PartialEq)]
pub struct TypeSpec {
    pub name: String,
    pub array_size: Option<Box<Expr>>,
}

/// Storage / parameter qualifier on a declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageQual {
    None,
    Const,
    In,
    Out,
    InOut,
    Uniform,
    Attribute,
    Varying,
}

/// Interpolation qualifier (`flat`, `smooth`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterpQual {
    Smooth,
    Flat,
}

/// Parsed `layout(...)` qualifiers.
#[derive(Clone, Debug, Default)]
pub struct LayoutQual {
    pub location: Option<u32>,
    pub binding: Option<u32>,
    pub std140: bool,
}

/// Full qualifiers on a top-level or local declaration.
#[derive(Clone, Debug)]
pub struct Qualifiers {
    pub storage: StorageQual,
    pub interp: InterpQual,
    pub layout: LayoutQual,
}

impl Default for Qualifiers {
    fn default() -> Self {
        Self {
            storage: StorageQual::None,
            interp: InterpQual::Smooth,
            layout: LayoutQual::default(),
        }
    }
}

/// A parsed GLSL translation unit.
#[derive(Clone, Debug)]
pub struct TranslationUnit {
    pub version: u32,
    pub items: Vec<TopItem>,
}

/// One top-level declaration in a GLSL shader.
#[derive(Clone, Debug)]
pub enum TopItem {
    Precision,
    StructDef(StructDef),
    InterfaceBlock(InterfaceBlock),
    GlobalVar(VarDecl),
    Function(FunctionDecl),
}

#[derive(Clone, Debug)]
pub struct StructDef {
    pub name: String,
    pub fields: Vec<StructField>,
}

#[derive(Clone, Debug)]
pub struct StructField {
    pub ty: TypeSpec,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct InterfaceBlock {
    pub quals: Qualifiers,
    pub block_name: String,
    pub fields: Vec<StructField>,
    pub instance_name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct VarDecl {
    pub quals: Qualifiers,
    pub ty: TypeSpec,
    pub declarators: Vec<Declarator>,
}

#[derive(Clone, Debug)]
pub struct Declarator {
    pub name: String,
    pub array_size: Option<Box<Expr>>,
    pub init: Option<Expr>,
}

#[derive(Clone, Debug)]
pub struct FunctionDecl {
    pub ret_ty: TypeSpec,
    pub name: String,
    pub params: Vec<Param>,
    /// `None` for forward declarations (prototypes).
    pub body: Option<Vec<Stmt>>,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub qual: StorageQual,
    pub ty: TypeSpec,
    pub name: String,
}

/// One statement inside a function body.
#[derive(Clone, Debug)]
pub enum Stmt {
    Empty,
    Block(Vec<Stmt>),
    Var(VarDecl),
    Expr(Expr),
    If {
        cond: Expr,
        then_br: Box<Stmt>,
        else_br: Option<Box<Stmt>>,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        step: Option<Expr>,
        body: Box<Stmt>,
    },
    While {
        cond: Expr,
        body: Box<Stmt>,
    },
    DoWhile {
        body: Box<Stmt>,
        cond: Expr,
    },
    Switch {
        expr: Expr,
        cases: Vec<SwitchCase>,
    },
    Break,
    Continue,
    Discard,
    Return(Option<Expr>),
}

#[derive(Clone, Debug)]
pub struct SwitchCase {
    /// `None` means `default:`.
    pub label: Option<Expr>,
    pub stmts: Vec<Stmt>,
}

/// Binary operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Shl,
    Shr,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    BitAnd,
    BitXor,
    BitOr,
    And,
    Xor,
    Or,
}

/// Assignment operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Shl,
    Shr,
    BitAnd,
    BitXor,
    BitOr,
}

/// Unary operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Plus,
    Neg,
    Not,
    BitNot,
    PreInc,
    PreDec,
    PostInc,
    PostDec,
}

/// Expression node.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Bool(bool),
    Int(i64, bool),
    Float(f64),
    Ident(String),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Assign(AssignOp, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
    ArrayCtor(String, Option<Box<Expr>>, Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Field(Box<Expr>, String),
    Comma(Vec<Expr>),
}
