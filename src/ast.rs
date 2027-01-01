//! JavaScript abstract syntax tree.
//!
//! Every node here has a direct lowering in `compiler.rs`. JS is
//! statement-oriented with brace-delimited blocks, so the tree separates `Stmt`
//! (blocks of these form a program/function body) from `Expr`. Numbers are all
//! IEEE-754 `f64`, matching JavaScript's single number type.

/// A source range as UTF-8 byte offsets `(start, end)` into the text the
/// parser read. `(0, 0)` means none was recorded (a `${…}` template field is
/// re-parsed from a copy, so its offsets would not point into the script).
/// `Function.prototype.toString` returns this slice (20.2.3.5).
pub type Span = (u32, u32);

/// A source position: one past the UTF-8 byte offset of a token in the text the
/// node was parsed from, so `0` means "none" (a synthetic node, or text the
/// parser could not map back — see `Parser::spans`). The compiler stores it in
/// the `lines` entry of the op the node lowers to, and the loader rebases it into
/// the host's source address space, which is what an error's source arrow and a
/// stack frame's `file:line:column` are read from.
pub type Pos = u32;

/// A binary operator (`a <op> b`). `&&`/`||`/`??` are `LogicalOp` because they
/// short-circuit and yield an operand value, not a coerced boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow, // **
    // Comparison
    Lt,
    Le,
    Gt,
    Ge,
    EqEqEq, // ===
    NeEqEq, // !==
    EqEq,   // ==  (loose, coercing)
    NeEq,   // !=
    // Bitwise / shift
    BitAnd,
    BitOr,
    BitXor,
    Shl,  // <<
    Shr,  // >>
    UShr, // >>>
    // `in` / `instanceof`
    In,
    InstanceOf,
}

/// A short-circuiting logical operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalOp {
    And,     // &&
    Or,      // ||
    Nullish, // ??
}

/// The operator carried by a COMPOUND assignment (`a += b`, `a ??= b`).
///
/// It rides on the [`Expr::Assign`] node rather than being desugared away at
/// parse time. The parser used to rewrite `a op= b` into `a = a op b`, which
/// duplicates the target expression — so every side effect in the target ran
/// TWICE. `o[k()] += 1` called `k` once in node and twice here, and the same
/// held for the logical forms even when they short-circuited and never wrote.
/// Duplication cannot be undone later by inspecting the tree, because
/// `o[k()] = o[k()] + 1` is a DIFFERENT program that legitimately calls `k`
/// twice and is structurally identical after the rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    /// `+= -= *= /= %= **= &= |= ^= <<= >>= >>>=` — always reads, computes, writes.
    Binary(BinOp),
    /// `&&= ||= ??=` — reads, and writes only if the read did not short-circuit.
    Logical(LogicalOp),
}

/// A unary prefix operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,    // -x
    Pos,    // +x
    Not,    // !x
    BitNot, // ~x
    TypeOf, // typeof x
    Void,   // void x
    Delete, // delete x
}

/// The kind of a variable declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclKind {
    Var,
    Let,
    Const,
}

/// The update (increment/decrement) operator, prefix or postfix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOp {
    Inc, // ++
    Dec, // --
}

/// A property of an object literal.
#[derive(Debug, Clone, PartialEq)]
pub enum Prop {
    /// `key: value` — `computed` marks `[expr]: value`.
    KeyValue {
        key: Expr,
        value: Expr,
        computed: bool,
    },
    /// `...spread`.
    Spread(Expr),
    /// `get key() {}` / `set key(v) {}` — an accessor property.
    Accessor {
        key: Expr,
        computed: bool,
        /// `true` for a getter, `false` for a setter.
        is_getter: bool,
        /// The accessor function (an `Expr::Function`).
        func: Expr,
    },
}

/// A JavaScript expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Null,
    Undefined,
    True,
    False,
    Number(f64),
    /// A `BigInt` literal as its canonical decimal digit string (`"123"` for
    /// `123n`). Lowered to a heap `JsObj::BigInt`.
    BigInt(String),
    /// A regex literal: `(pattern, flags)`. Lowered to a `JsObj::RegExp`.
    Regex(String, String),
    Str(String),
    /// A template literal: alternating literal quasis and interpolated exprs.
    /// `quasis.len() == exprs.len() + 1`.
    Template {
        quasis: Vec<String>,
        exprs: Vec<Expr>,
    },
    /// A tagged template `` tag`a${x}b` ``: calls `tag(strings, ...values)` where
    /// `strings` is the cooked-quasi array carrying a `.raw` array of `raws`.
    TaggedTemplate {
        tag: Box<Expr>,
        quasis: Vec<String>,
        raws: Vec<String>,
        exprs: Vec<Expr>,
    },

    /// A bare identifier (`x`); the compiler resolves scope at runtime.
    Ident(String),
    /// `this`.
    This,
    /// `super` (only valid as `super(...)` call callee or `super.x` object).
    Super,
    /// `new.target`.
    NewTarget,
    /// `yield expr` / `yield* expr` / `yield` (generator).
    Yield {
        arg: Option<Box<Expr>>,
        delegate: bool,
    },
    /// `await expr` (async function), at the `await` keyword: where a
    /// suspension that never resumes is reported.
    Await(Box<Expr>, Pos),
    /// A `class` expression.
    Class(Box<ClassNode>),

    Array(Vec<Expr>),
    /// An elided array-literal element (`[1,,3]`) — a HOLE, which reads back as
    /// `undefined` but is not an own property. Distinct from `Expr::Undefined`
    /// so `compile_array` can record it and `destructure_array` can skip it.
    Hole,
    Object(Vec<Prop>),
    /// `...expr` — a spread element (array/call).
    Spread(Box<Expr>),

    Logical(LogicalOp, Box<Expr>, Box<Expr>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),

    /// `test ? cons : alt`.
    Conditional {
        test: Box<Expr>,
        cons: Box<Expr>,
        alt: Box<Expr>,
    },

    /// `target = value`, or a compound `target op= value` when `op` is `Some`.
    ///
    /// A compound assignment evaluates the target reference ONCE: for
    /// `o[k()] += 1` the object and the key are computed a single time, the
    /// old value is read through them, and the result is written back through
    /// the same reference (ECMA-262 13.15.2).
    Assign {
        target: Box<Expr>,
        op: Option<AssignOp>,
        value: Box<Expr>,
    },
    /// `++x` / `x++` / `--x` / `x--`.
    Update {
        op: UpdateOp,
        prefix: bool,
        target: Box<Expr>,
    },

    /// A call `func(args)`. `optional` marks `?.(`.
    Call {
        func: Box<Expr>,
        args: Vec<Expr>,
        optional: bool,
        /// Where V8 places the call for an error or a stack frame — see [`Pos`].
        pos: Pos,
    },
    /// `new Ctor(args)`.
    New {
        callee: Box<Expr>,
        args: Vec<Expr>,
        /// The `new` keyword — see [`Pos`].
        pos: Pos,
    },
    /// `value.name` — `optional` marks `?.name`.
    Member {
        object: Box<Expr>,
        property: String,
        optional: bool,
        /// The property name — see [`Pos`].
        pos: Pos,
    },
    /// `value[expr]` — `optional` marks `?.[expr]`.
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
        optional: bool,
        /// The `[` — see [`Pos`].
        pos: Pos,
    },

    /// A function expression / arrow function.
    Function {
        params: Vec<Param>,
        body: FnBody,
        is_arrow: bool,
        name: Option<String>,
        is_generator: bool,
        is_async: bool,
        /// True for a MethodDefinition (`{ m(){} }`, `{ get x(){} }`) rather
        /// than an ordinary function expression. A non-generator method owns no
        /// `prototype` property (10.2.5 runs only for ordinary functions).
        is_method: bool,
        /// The definition's source text: from `async`/`function`/`get`/`*`/the
        /// key or the arrow's parameters, to its last token.
        span: Span,
    },

    /// `,`-sequence expression: evaluate all, yield the last.
    Sequence(Vec<Expr>),
}

/// A `class` declaration/expression body.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassNode {
    pub name: Option<String>,
    /// The `extends` expression, if any.
    pub parent: Option<Box<Expr>>,
    pub members: Vec<ClassMember>,
    /// `class` through the closing brace.
    pub span: Span,
}

/// One member of a class body: a method, accessor, or field, on the instance or
/// static side.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassMember {
    /// The property key (an `Expr::Str` for a plain name, or any expr when
    /// `computed`).
    pub key: Expr,
    pub computed: bool,
    pub kind: MemberKind,
    pub is_static: bool,
    pub is_generator: bool,
    pub is_async: bool,
    /// Params + body for a method/accessor/constructor.
    pub params: Vec<Param>,
    pub body: Vec<Stmt>,
    /// Initializer expression for a field (`x = expr;`).
    pub field_init: Option<Expr>,
    /// A method's source, from its first modifier after `static` (or its
    /// key) to the closing brace.
    pub span: Span,
}

/// The kind of a class member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    Constructor,
    Method,
    Get,
    Set,
    Field,
    /// A `static { … }` initialization block (ES2022). It has no key and no
    /// parameters: only `body` is meaningful, and it runs once at class-definition
    /// time with `this` bound to the constructor.
    StaticBlock,
}

/// A function/arrow body: either a brace-delimited statement list or (arrow) a
/// single expression whose value is returned.
#[derive(Debug, Clone, PartialEq)]
pub enum FnBody {
    Block(Vec<Stmt>),
    Expr(Box<Expr>),
}

/// A formal parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    /// The binding target — an `Ident`, or an array/object pattern (also an
    /// `Expr::Array`/`Expr::Object` used as a destructuring target).
    pub pattern: Expr,
    /// `= default`.
    pub default: Option<Expr>,
    /// `...rest`.
    pub rest: bool,
}

/// One `case`/`default` clause of a `switch`.
#[derive(Debug, Clone, PartialEq)]
pub struct SwitchCase {
    /// `None` for the `default:` clause.
    pub test: Option<Expr>,
    pub body: Vec<Stmt>,
}

/// A single declarator inside a `var`/`let`/`const`.
#[derive(Debug, Clone, PartialEq)]
pub struct Declarator {
    pub target: Expr,
    pub init: Option<Expr>,
    /// Where each name the target binds is written, in source order — what
    /// an early error such as a redeclaration is reported at. Empty when the
    /// declaration was synthesised or parsed without source spans.
    pub bound: Vec<(String, Pos)>,
}

/// A JavaScript statement.
#[derive(Debug, Clone, PartialEq)]
pub enum StmtKind {
    /// An expression evaluated for effect (value discarded).
    Expr(Expr),
    /// `var`/`let`/`const` declaration list.
    Decl {
        kind: DeclKind,
        decls: Vec<Declarator>,
    },
    /// `{ ... }` block.
    Block(Vec<Stmt>),
    /// `function name(params) { body }`.
    FuncDecl {
        name: String,
        params: Vec<Param>,
        body: Vec<Stmt>,
        is_generator: bool,
        is_async: bool,
        span: Span,
    },
    /// `class Name … { … }`.
    ClassDecl(ClassNode),

    If {
        test: Expr,
        cons: Box<Stmt>,
        alt: Option<Box<Stmt>>,
    },
    While {
        test: Expr,
        body: Box<Stmt>,
    },
    /// `with (object) body` (sloppy mode only): `body` resolves identifiers
    /// against `object` first.
    With {
        object: Expr,
        body: Box<Stmt>,
    },
    DoWhile {
        body: Box<Stmt>,
        test: Expr,
    },
    /// C-style `for (init; test; update) body`.
    For {
        init: Option<Box<Stmt>>,
        test: Option<Expr>,
        update: Option<Expr>,
        body: Box<Stmt>,
    },
    /// `for (decl of iterable) body`. `is_await` marks `for await (…)`.
    ForOf {
        decl_kind: Option<DeclKind>,
        target: Expr,
        iter: Expr,
        body: Box<Stmt>,
        is_await: bool,
    },
    /// `for (decl in object) body`.
    ForIn {
        decl_kind: Option<DeclKind>,
        target: Expr,
        object: Expr,
        body: Box<Stmt>,
    },
    Switch {
        disc: Expr,
        cases: Vec<SwitchCase>,
    },

    /// `label: stmt` — a labeled statement (typically a loop), targetable by
    /// `break label` / `continue label`.
    Labeled {
        label: String,
        body: Box<Stmt>,
    },

    Return(Option<Expr>),
    Break(Option<String>),
    Continue(Option<String>),
    Throw(Expr),
    Try {
        block: Vec<Stmt>,
        handler: Option<(Option<Expr>, Vec<Stmt>)>, // (param pattern, body)
        finalizer: Option<Vec<Stmt>>,
    },

    /// An `import` declaration (module code only, top level).
    Import(ImportDecl),
    /// An `export` declaration (module code only, top level).
    Export(ExportDecl),

    Empty,
}

/// One binding an `import` declaration introduces (16.2.2).
#[derive(Debug, Clone, PartialEq)]
pub enum ImportSpec {
    /// `import local from …` — the imported name is `default`.
    Default(String),
    /// `import * as local from …`.
    Namespace(String),
    /// `import { imported as local } from …` (`imported` may be a string literal
    /// name such as `"a b"`).
    Named { imported: String, local: String },
}

/// `import … from "specifier" with { … }` — the bindings may be empty
/// (`import "m"` evaluates the module for its effects only).
#[derive(Debug, Clone, PartialEq)]
pub struct ImportDecl {
    pub specifier: String,
    pub specs: Vec<ImportSpec>,
    /// The `with { type: "json" }` import attributes, in source order.
    pub attributes: Vec<(String, String)>,
    /// The source range of the `{ … }` named-imports clause, `(0, 0)` when
    /// there is none — node quotes it back in the error for a named import a
    /// CommonJS module does not provide.
    pub clause: Span,
}

/// `local as exported` inside `export { … }`. Without a `from` clause `local`
/// names a binding of this module; with one it is a name the requested module
/// exports.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportSpec {
    pub local: String,
    pub exported: String,
}

/// The forms of an `export` declaration (16.2.3).
#[derive(Debug, Clone, PartialEq)]
pub enum ExportDecl {
    /// `export var|let|const …`, `export function …`, `export class …`.
    Decl(Box<Stmt>),
    /// `export default function …` / `export default class …`: a `FuncDecl` or
    /// `ClassDecl` whose name is `default` when the source gave none.
    DefaultDecl(Box<Stmt>),
    /// `export default <AssignmentExpression>;`.
    DefaultExpr(Expr),
    /// `export { a, b as c }`, or `export { a } from "m"` when `from` is set.
    Named {
        specs: Vec<ExportSpec>,
        from: Option<String>,
        attributes: Vec<(String, String)>,
    },
    /// `export * from "m"`, or `export * as alias from "m"`.
    Star {
        alias: Option<String>,
        from: String,
        attributes: Vec<(String, String)>,
    },
}

/// A statement plus its 1-based source line and the [`Pos`] of its first token.
#[derive(Debug, Clone, PartialEq)]
pub struct Stmt {
    pub kind: StmtKind,
    pub line: u32,
    pub pos: Pos,
}

impl Stmt {
    pub fn new(kind: StmtKind, line: u32) -> Stmt {
        Stmt { kind, line, pos: 0 }
    }
    pub fn at(kind: StmtKind, line: u32, pos: Pos) -> Stmt {
        Stmt { kind, line, pos }
    }
}

impl From<StmtKind> for Stmt {
    /// Wrap a `StmtKind` as a synthetic statement (line 0).
    fn from(kind: StmtKind) -> Stmt {
        Stmt {
            kind,
            line: 0,
            pos: 0,
        }
    }
}

/// Whether an identifier token spells a private name (`#x`).
pub fn is_private(name: &str) -> bool {
    name.starts_with('#')
}
