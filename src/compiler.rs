//! Lower the JavaScript AST to `fusevm::Chunk`.
//!
//! Native fusevm ops carry arithmetic (`+ - * / % **`), the relational
//! comparisons (`< <= > >=`) and boolean short-circuit so the JIT can trace
//! them; the strict numeric hook (host) supplies JS semantics for non-numeric
//! operands (string concat, coercion). Everything JS-specific — name access,
//! member/index access, calls, object/array construction, iteration — lowers to
//! a `CallBuiltin` that lands in `builtins.rs`.
//!
//! Conditions are normalized through the `TRUTHY` builtin before a native
//! `JumpIfFalse`, because JS truthiness differs from fusevm's default numeric
//! truthiness. Compiler-internal name strings travel as native `Value::Str`
//! constants; JS-level strings are always heap objects built by `MKSTR`.

use crate::ast::*;
use crate::host::{binop as bop, brand, member, ops, unop, unwind, FuncDef, ParamSlot, TryDef};
use fusevm::{Chunk, ChunkBuilder, Op, Value};

/// A compiled program: the top-level chunk plus the function template table and
/// the try-block table.
#[derive(Default)]
pub struct Program {
    pub main: Chunk,
    pub functions: Vec<(String, FuncDef)>,
    pub tries: Vec<TryDef>,
    /// Whether the program's own top level is strict (`'use strict'` as its
    /// first statement). A FUNCTION carries its strictness in its `FuncDef`;
    /// the top level had nowhere to put it, so the module frame stayed sloppy
    /// and a refused write never threw there even though the compiler had
    /// already emitted the strict ASSIGNMENT opcodes.
    pub strict: bool,
    /// The text the program was parsed from, which every function's `span`
    /// indexes. Installed on the host by `load_merged`.
    pub source: Option<std::sync::Arc<str>>,
}

/// Rebase every func-id and try-id reference so its ids sit above those already
/// loaded on the host (needed only for incremental loading; a no-op for a single
/// run).
pub fn rebase_program(prog: &mut Program, func_off: usize, try_off: usize) {
    if func_off == 0 && try_off == 0 {
        return;
    }
    rebase_chunk(&mut prog.main, func_off, try_off);
    for (_, f) in &mut prog.functions {
        rebase_chunk(&mut f.chunk, func_off, try_off);
    }
    for t in &mut prog.tries {
        rebase_chunk(&mut t.block, func_off, try_off);
        if let Some((_, hb)) = &mut t.handler {
            rebase_chunk(hb, func_off, try_off);
        }
        if let Some(f) = &mut t.finalizer {
            rebase_chunk(f, func_off, try_off);
        }
    }
}

fn rebase_chunk(chunk: &mut Chunk, func_off: usize, try_off: usize) {
    for i in 1..chunk.ops.len() {
        let off = match chunk.ops[i] {
            Op::CallBuiltin(id, _) if id == ops::MKFUNC => func_off,
            Op::CallBuiltin(id, 4) if id == ops::MKCLASS => func_off,
            Op::CallBuiltin(id, 1) if id == ops::TRY => try_off,
            _ => continue,
        };
        if off == 0 {
            continue;
        }
        if let Op::LoadInt(v) = &mut chunk.ops[i - 1] {
            *v += off as i64;
        }
    }
    for sub in &mut chunk.sub_chunks {
        rebase_chunk(sub, func_off, try_off);
    }
}

/// A node's source position over the ops `start..end` it compiled to.
struct PosMark {
    start: usize,
    end: usize,
    pos: Pos,
    scope: PosScope,
}

/// Which of a node's ops its position is given to.
#[derive(Clone, Copy)]
enum PosScope {
    /// A statement: every op no nested node placed — V8's statement position,
    /// which is where an error in an unplaced sub-expression is reported.
    Statement,
    /// A call, `new`, or property access: only the op that performs it (its
    /// last builtin call), the one that raises or calls out. Its operands keep
    /// their own places, as V8's expression positions do: an unbound `o` in
    /// `o.p` is not reported at `p`.
    Operation,
}

/// Move a chunk's source positions (script-relative [`Pos`] values in its
/// `lines`) into the script's range of the host's source address space, which
/// starts at `base`; with no range (`None`) the positions are dropped.
pub fn rebase_positions(chunk: &mut Chunk, base: Option<u32>) {
    for p in chunk.lines.iter_mut().filter(|p| **p != 0) {
        *p = base.map_or(0, |b| b + *p - 1);
    }
    for sub in &mut chunk.sub_chunks {
        rebase_positions(sub, base);
    }
}

/// The binding scope a declaration keyword introduces.
fn bind_mode(kind: DeclKind) -> BindMode {
    match kind {
        DeclKind::Var => BindMode::Var,
        DeclKind::Let => BindMode::Lexical,
        DeclKind::Const => BindMode::Const,
    }
}

/// How a binding site introduces its name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BindMode {
    /// Plain assignment to an existing binding (`x = 1`, a for-of head without
    /// `let`/`const`/`var`).
    Assign,
    /// `let`/`class`: bound in the innermost BLOCK scope.
    Lexical,
    /// `const`: block-scoped like `Lexical`, but IMMUTABLE — a later assignment
    /// to the name throws `TypeError: Assignment to constant variable.`
    Const,
    /// `var` / a hoisted function declaration: bound at FUNCTION scope.
    Var,
}

/// Break/continue jump fixups for a loop or switch.
struct LoopCtx {
    breaks: Vec<usize>,
    continues: Vec<usize>,
    /// Block-scope depth the `break` target expects; a `break` from inside nested
    /// blocks pops back down to it first.
    break_depth: usize,
    /// Block-scope depth the `continue` target expects.
    continue_depth: usize,
    /// Number of iterators on the VM stack inside this loop's body.
    iter_depth: usize,
    /// Whether `continue` binds here (true for loops, false for `switch`).
    catches_continue: bool,
    /// The source label attached to this loop/block, if any (`outer: for …`),
    /// so labeled `break outer` / `continue outer` can target it directly.
    label: Option<String>,
}

#[derive(Default)]
pub struct Compiler {
    /// Pending short-circuit jumps for the optional chain being lowered, one
    /// frame per chain.
    ///
    /// `?.` short-circuits the WHOLE chain to its right, not just its own link:
    /// `o.a?.b.c` is `undefined` when `o.a` is nullish, and never reads `.c`
    /// off it. Each `?.` therefore parks its jump here and the chain's ROOT
    /// patches every one of them to the end. An empty stack means no chain is
    /// open, so a `?.` outside one patches itself as before.
    opt_chain: Vec<Vec<usize>>,
    /// Compiling a Script whose COMPLETION VALUE is observable — what `eval`
    /// returns. Every expression statement then stores into `.completion`
    /// instead of discarding its value, which is how the "last non-empty
    /// completion" rule (14.x, `UpdateEmpty`) falls out without threading a
    /// value through each statement form. Cleared inside a nested function
    /// body, whose statements are not the script's.
    completion: bool,
    functions: Vec<(String, FuncDef)>,
    tries: Vec<TryDef>,
    loops: Vec<LoopCtx>,
    tmp: usize,
    /// A label seen immediately before a loop, consumed by that loop's `LoopCtx`
    /// (`outer: for (…)`); `None` once claimed.
    pending_label: Option<String>,
    /// Source text of the expression an object pattern is being destructured
    /// FROM, set by the declaration or assignment site. Node names it in the
    /// error a nullish source raises — `Cannot destructure property 'w' of 'v'
    /// as it is null` — and the pattern compiler only has the VALUE.
    destructure_src: Option<String>,
    /// Whether `destructure_src` came from a DECLARATION's initializer rather
    /// than from an assignment target. Node names the source in a
    /// not-iterable error only for a declaration: `const [x] = o` is `o is not
    /// iterable`, while `[y] = o` reports the TYPE.
    destructure_is_decl: bool,
    /// Emit per-statement `DBG_LINE` markers for the DAP debugger (`node --dap`).
    debug: bool,
    /// Index into `loops` of the first loop opened by the chunk being emitted.
    /// A `break`/`continue` targeting a loop BELOW this index leaves the current
    /// chunk (a `try` body is compiled as its own chunk), so it cannot be a plain
    /// jump and is raised as a signal instead.
    chunk_loop_base: usize,
    /// Whether this chunk contains a signal-raising `break`/`continue`, so loops
    /// in it must re-dispatch a still-pending signal when they exit.
    chunk_signals: bool,
    /// Number of block scopes open at the current emission point, so a jump out of
    /// them can pop exactly the right number.
    scope_depth: usize,
    /// True while compiling an `async function*` body, where `yield*` must drive
    /// the delegate through the ASYNC iteration protocol.
    in_async_generator: bool,
    /// Number of for-of/for-in iterators parked on the VM stack at this point. A
    /// `break`/`continue` that leaves such a loop must close and drop its iterator,
    /// otherwise the enclosing loop's `FORITER` would peek at the wrong one.
    iter_depth: usize,
    /// Whether the code being emitted is in STRICT mode — a `'use strict'`
    /// directive prologue on the program or an enclosing function body, or a
    /// class body (which is strict unconditionally). The only difference it
    /// makes here is `PutValue` on an unresolvable reference: strict code throws
    /// `ReferenceError` where sloppy code creates a global.
    strict: bool,
    /// Callee SOURCE TEXT per call op of the chunk being emitted, handed to the
    /// host when the chunk is built so a failed call can name the callee the way
    /// the source wrote it. Saved and restored around every nested chunk.
    call_sites: Vec<(usize, String)>,
    /// Source positions for the chunk being emitted, innermost node first;
    /// `finish_chunk` writes them into the chunk's `lines`.
    pos_marks: Vec<PosMark>,
    /// Parked-iterator depth per `yield` op of the chunk being emitted, so an
    /// injected `.return()`/`.throw()` can close the `for…of` / `yield*`
    /// iterators the halt would otherwise abandon.
    yield_sites: Vec<(usize, usize)>,
    /// Locals of the chunk being emitted that live in fusevm frame slots rather
    /// than the host's scope chain — see [`crate::slots`]. Empty for a chunk the
    /// analysis refused, so `slot_of` answering `None` is the old path.
    slots: crate::slots::Plan,
    /// Number of tagged-template sites emitted so far in this compilation, so
    /// each site carries an ordinal the runtime can cache its template object
    /// under. Monotonic across the whole compilation rather than per chunk: two
    /// textually identical arrow bodies are separate chunks, and this operand is
    /// what makes their bytecode — and therefore their chunk hashes — differ.
    tmpl_sites: u64,
    /// Set by `build_arrow` for the one `build_function` call it makes: an arrow
    /// has no `arguments` object of its own to alias.
    arrow_next: bool,
    /// Counter for the hidden slots static-field initializers are called
    /// through (see `emit_static_initializer`).
    static_init_n: usize,
    /// While a `finally` block is compiled inside a completion-valued program:
    /// `(its own register, the enclosing register)`. A `finally` that completes
    /// normally discards its value (14.15.3), so its statements write a
    /// register of their own; a `break`/`continue` that LEAVES it completes the
    /// whole `try` statement with the value the block had produced so far
    /// (`undefined` if none), so that register is copied outward just before
    /// the jump.
    finalizer_completion: Option<(String, String)>,
    /// The register expression statements write while `completion` is on;
    /// empty means the program-level [`COMPLETION_SLOT`].
    completion_slot: String,
    /// `(op index, parked-iterator depth)` at every point of the chunk being
    /// emitted where that depth changes, so `finish_chunk` can record the depth
    /// for every builtin call — the error path needs it to close the iterators a
    /// throw abandons.
    iter_events: Vec<(usize, usize)>,
    /// How many `with` bodies enclose the code being emitted, nested functions
    /// included. Inside one, an identifier may resolve to a property of the
    /// `with` object, so every name access goes through the `WITH_*` ops and no
    /// local lives in a frame slot.
    with_depth: usize,
}

// ── early errors: duplicate lexical declarations ─────────────────────────────

/// The names strict code may not BIND or ASSIGN to (13.1.1, 14.3.1.1).
const RESERVED_IN_STRICT: [&str; 2] = ["eval", "arguments"];

/// `SyntaxError: Unexpected eval or arguments in strict mode` — raised for a
/// binding, a parameter, an assignment target and an update target alike.
fn strict_reserved_error() -> String {
    "SyntaxError: Unexpected eval or arguments in strict mode".to_string()
}

/// Reject a duplicate lexical declaration before anything runs, as node does.
///
/// `let a = 1; let a = 2;` is a SyntaxError at PARSE time in node, and this
/// engine ran it — the second declaration simply won. That is the gap that lets
/// a genuine double-declaration bug through silently, and it bit three test
/// files in this repo whose collisions node rejected and this accepted.
///
/// Deliberately narrow, since a false positive REJECTS a program that works:
/// only the three collisions the spec is unambiguous about are reported —
/// two lexical declarations of one name in the same statement list, a lexical
/// name that a `var` in the same subtree hoists onto, and a lexical name
/// colliding with a function declaration beside it. Repeated `var`s, and the
/// same name in nested scopes, stay legal.
///
/// V8 finds a collision while parsing, when the second of the two
/// declarations is reached, so the one reported is the collision whose later
/// declaration comes first in the source, and the report's arrow underlines
/// that declaration's name (`parser::note_error_span`).
pub fn check_early_errors(stmts: &[Stmt]) -> Result<(), String> {
    let mut found = None;
    redeclarations(stmts, &mut found);
    check_redeclared(found)
}

/// Report the collision [`redeclarations`] found, if any.
fn check_redeclared(found: Option<Binding>) -> Result<(), String> {
    match found {
        Some(b) => {
            crate::parser::note_error_span(b.pos, b.end);
            Err(already_declared(&b.name))
        }
        None => Ok(()),
    }
}

/// A declared name and the span V8 reports a collision with it at: the first
/// character of the name for a variable, the first of the declaration for a
/// function, the whole declaration for a class. `end` 0 is that one
/// character; `pos` 0 is a declaration with no source position.
#[derive(Clone)]
struct Binding {
    name: String,
    pos: Pos,
    end: Pos,
}

/// The bindings a declaration target introduces, each placed where `bound`
/// (the parser's record of the target) says its name is written.
fn bindings_at(target: &Expr, bound: &[(String, Pos)]) -> Vec<Binding> {
    let mut names = Vec::new();
    pattern_names(target, &mut names);
    names
        .into_iter()
        .map(|name| {
            let pos = bound.iter().find(|(n, _)| *n == name).map_or(0, |b| b.1);
            Binding { name, pos, end: 0 }
        })
        .collect()
}

/// Where a declaration spanning `span` starts, as a [`Pos`] (0: unplaced).
fn span_pos(span: Span) -> Pos {
    if span == (0, 0) {
        0
    } else {
        span.0 + 1
    }
}

/// Keep the collision whose reported declaration comes first in the source;
/// one with no position is reported only when no placed one is found.
fn note_redeclared(found: &mut Option<Binding>, b: &Binding) {
    let key = |b: &Binding| if b.pos == 0 { Pos::MAX } else { b.pos };
    if !found.as_ref().is_some_and(|f| key(b) >= key(f)) {
        *found = Some(b.clone());
    }
}

/// The later of two colliding declarations — the one V8 reports.
fn later<'a>(a: &'a Binding, b: &'a Binding) -> &'a Binding {
    if a.pos > b.pos {
        a
    } else {
        b
    }
}

/// Note every collision in the statement list `stmts` and the lists nested in
/// it, and hand back the list's own lexical declarations.
fn redeclarations(stmts: &[Stmt], found: &mut Option<Binding>) -> Vec<Binding> {
    let mut lexical: Vec<Binding> = Vec::new();
    let mut functions: Vec<Binding> = Vec::new();
    let mut declare_lexical = |b: Binding, found: &mut Option<Binding>| {
        if let Some(prev) = lexical.iter().find(|l| l.name == b.name) {
            note_redeclared(found, later(prev, &b));
        }
        lexical.push(b);
    };
    for st in stmts {
        match &st.kind {
            StmtKind::Decl { kind, decls } if !matches!(kind, DeclKind::Var) => {
                for d in decls {
                    for b in bindings_at(&d.target, &d.bound) {
                        declare_lexical(b, found);
                    }
                }
            }
            StmtKind::ClassDecl(c) => {
                if let Some(n) = &c.name {
                    let pos = span_pos(c.span);
                    let end = if pos == 0 { 0 } else { c.span.1 + 1 };
                    declare_lexical(
                        Binding {
                            name: n.clone(),
                            pos,
                            end,
                        },
                        found,
                    );
                }
            }
            StmtKind::FuncDecl { name, span, .. } => functions.push(Binding {
                name: name.clone(),
                pos: span_pos(*span),
                end: 0,
            }),
            _ => {}
        }
    }
    // A function declaration and a lexical binding of the same name cannot
    // share a scope, whichever order they appear in.
    for f in &functions {
        for l in lexical.iter().filter(|l| l.name == f.name) {
            note_redeclared(found, later(f, l));
        }
    }
    // A `var` anywhere below hoists PAST any block between it and its function
    // scope, so it collides with a lexical name declared here.
    let mut vars: Vec<Binding> = Vec::new();
    for st in stmts {
        collect_var_bindings(st, &mut vars);
    }
    for l in &lexical {
        for v in vars.iter().filter(|v| v.name == l.name) {
            note_redeclared(found, later(v, l));
        }
    }
    // Each nested statement list is its own scope.
    for st in stmts {
        nested_redeclarations(&st.kind, found);
    }
    lexical
}

/// [`check_early_errors`] for a function body, which also may not redeclare a
/// parameter lexically (`function f(a) { let a }`, 15.2.1).
fn check_function_body(params: &[Param], body: &[Stmt]) -> Result<(), String> {
    let mut found = None;
    let lexical = redeclarations(body, &mut found);
    let mut names = Vec::new();
    for p in params {
        pattern_names(&p.pattern, &mut names);
    }
    for l in lexical.iter().filter(|l| names.contains(&l.name)) {
        note_redeclared(&mut found, l);
    }
    check_redeclared(found)
}

fn already_declared(name: &str) -> String {
    format!("SyntaxError: Identifier '{name}' has already been declared")
}

/// Recurse into the statement lists that form their own scopes. A function
/// BODY is checked when that function is compiled (`build_function`), so the
/// walk does not descend into one here.
fn nested_redeclarations(k: &StmtKind, found: &mut Option<Binding>) {
    match k {
        StmtKind::Block(b) => {
            redeclarations(b, found);
        }
        StmtKind::If { cons, alt, .. } => {
            nested_redeclarations(&cons.kind, found);
            if let Some(a) = alt {
                nested_redeclarations(&a.kind, found);
            }
        }
        StmtKind::While { body, .. }
        | StmtKind::DoWhile { body, .. }
        | StmtKind::With { body, .. }
        | StmtKind::Labeled { body, .. } => nested_redeclarations(&body.kind, found),
        // A `for (let …)` head is its own scope, and a `var` in the body hoists
        // THROUGH it onto the same name — a collision no block-level check sees.
        StmtKind::ForOf {
            decl_kind: Some(kind),
            target,
            body,
            ..
        }
        | StmtKind::ForIn {
            decl_kind: Some(kind),
            target,
            body,
            ..
        } if !matches!(kind, DeclKind::Var) => {
            let mut head = Vec::new();
            pattern_names(target, &mut head);
            let mut vars = Vec::new();
            collect_var_bindings(body, &mut vars);
            for v in vars.iter().filter(|v| head.contains(&v.name)) {
                note_redeclared(found, v);
            }
            nested_redeclarations(&body.kind, found);
        }
        StmtKind::ForOf { body, .. } | StmtKind::ForIn { body, .. } => {
            nested_redeclarations(&body.kind, found)
        }
        StmtKind::For { body, .. } => nested_redeclarations(&body.kind, found),
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            redeclarations(block, found);
            if let Some((param, h)) = handler {
                // The catch parameter and the handler body's lexical
                // declarations share a scope (14.15.1).
                let lexical = redeclarations(h, found);
                let mut names = Vec::new();
                if let Some(p) = param {
                    pattern_names(p, &mut names);
                }
                for l in lexical.iter().filter(|l| names.contains(&l.name)) {
                    note_redeclared(found, l);
                }
            }
            if let Some(f) = finalizer {
                redeclarations(f, found);
            }
        }
        StmtKind::Switch { cases, .. } => {
            // Every case shares ONE block scope, so their statements are
            // checked together rather than case by case.
            let all: Vec<Stmt> = cases.iter().flat_map(|c| c.body.clone()).collect();
            redeclarations(&all, found);
        }
        _ => {}
    }
}

/// Compile a parsed program. `debug` enables per-statement DAP line markers.
pub fn compile(stmts: &[Stmt], debug: bool) -> Result<Program, String> {
    let mut c = Compiler {
        opt_chain: Vec::new(),
        debug,
        // Under `--dap` the debugger reads scopes by name out of the host, and a
        // slot has no name, so a debug run keeps every local a binding.
        slots: if debug {
            Default::default()
        } else {
            crate::slots::plan(&[], stmts, true)
        },
        strict: has_use_strict(stmts),
        ..Default::default()
    };
    check_early_errors(stmts)?;
    let mut b = ChunkBuilder::new();
    // Hoist function declarations to the top (JS function hoisting).
    c.hoist_vars(&mut b, stmts)?;
    c.hoist_lexical(&mut b, stmts);
    c.hoist_funcs(&mut b, stmts)?;
    c.compile_stmts(&mut b, stmts)?;
    Ok(Program {
        main: c.finish_chunk(b),
        functions: c.functions,
        tries: c.tries,
        strict: c.strict,
        source: None,
    })
}

/// Compile leaving the value of the final top-level expression statement on the
/// stack (the program's completion value), for `eval`/`vm.runInThisContext`. A
/// non-expression final statement leaves nothing (→ `undefined`).
pub fn compile_completion(stmts: &[Stmt], debug: bool) -> Result<Program, String> {
    compile_completion_strict(stmts, debug, false, false)
}

/// As [`compile_completion`], but with the CALLER's strictness folded in.
///
/// A direct `eval` inherits it (19.2.1.1 step 10), which decides every strict
/// early error inside the evaluated source: `eval('delete x')` in strict code
/// is a SyntaxError, and compiling the source on its own could not see that.
pub fn compile_completion_strict(
    stmts: &[Stmt],
    debug: bool,
    caller_strict: bool,
    in_with: bool,
) -> Result<Program, String> {
    let mut c = Compiler {
        opt_chain: Vec::new(),
        debug,
        strict: caller_strict || has_use_strict(stmts),
        // A direct `eval` inside a `with` body names things through the `with`
        // object too.
        with_depth: usize::from(in_with),
        ..Default::default()
    };
    check_early_errors(stmts)?;
    let mut b = ChunkBuilder::new();
    // The completion register, declared before anything can write it. A name no
    // source text can spell, like the `.param<n>` slots a destructured
    // parameter uses.
    c.name_const(&mut b, COMPLETION_SLOT);
    b.emit(Op::LoadUndef, 0);
    b.emit(Op::CallBuiltin(ops::DECLARE, 2), 0);
    b.emit(Op::Pop, 0);
    c.completion = true;
    c.hoist_vars(&mut b, stmts)?;
    // The eval's own `let`/`const`/`class` exist from its start, in their dead
    // zone (19.2.1.3 EvalDeclarationInstantiation step 15), as a script's do.
    c.hoist_lexical(&mut b, stmts);
    c.hoist_funcs(&mut b, stmts)?;
    c.compile_stmts(&mut b, stmts)?;
    c.completion = false;
    c.name_const(&mut b, COMPLETION_SLOT);
    b.emit(Op::CallBuiltin(ops::GETLOCAL, 1), 0);
    Ok(Program {
        main: c.finish_chunk(b),
        functions: c.functions,
        tries: c.tries,
        strict: c.strict,
        source: None,
    })
}

impl Compiler {
    /// `UpdateEmpty(result, undefined)` — the step `if`, every loop, `try` and
    /// `switch` apply to their own completion (14.6.7, 14.7.x, 14.11.x,
    /// 14.15.3). Each therefore always produces a VALUE: `1; if(0){2}` is
    /// `undefined`, not 1, and a `break` out of a loop body discards what
    /// earlier iterations accumulated. A block, a labelled statement, `;` and
    /// every declaration propagate empty instead and are not reset here.
    fn reset_completion_for_finalizer_exit(&mut self, b: &mut ChunkBuilder) {
        let Some((own, outer)) = self.finalizer_completion.clone() else {
            return;
        };
        self.name_const(b, &outer);
        self.name_const(b, &own);
        b.emit(Op::CallBuiltin(ops::GETLOCAL, 1), 0);
        b.emit(Op::CallBuiltin(ops::SETLOCAL, 2), 0);
        b.emit(Op::Pop, 0);
    }

    /// The register the running statement list accumulates its value in.
    fn cslot(&self) -> String {
        if self.completion_slot.is_empty() {
            COMPLETION_SLOT.to_string()
        } else {
            self.completion_slot.clone()
        }
    }

    fn reset_completion(&mut self, b: &mut ChunkBuilder) {
        if !self.completion {
            return;
        }
        let slot = self.cslot();
        self.name_const(b, &slot);
        b.emit(Op::LoadUndef, 0);
        b.emit(Op::CallBuiltin(ops::SETLOCAL, 2), 0);
        b.emit(Op::Pop, 0);
    }
}

/// The hidden binding a completion-valued Script accumulates into. Leading dot:
/// no source text can name it, so nothing a script declares can collide.
const COMPLETION_SLOT: &str = ".completion";

/// Does this statement list open with a `"use strict"` directive prologue?
///
/// A directive prologue is the run of leading statements that are nothing but a
/// string literal, so `"use strict"` counts only while every statement before it
/// is also one.
fn has_use_strict(stmts: &[Stmt]) -> bool {
    for s in stmts {
        match &s.kind {
            StmtKind::Expr(e) => match e {
                Expr::Str(v) if v == "use strict" => return true,
                Expr::Str(_) => continue,
                _ => return false,
            },
            _ => return false,
        }
    }
    false
}

/// The callee's source text, re-printed from its AST the way V8's `CallPrinter`
/// does for the `TypeError` a failed call raises: `o.a.b`, `o[k]`, `"s".x`,
/// `3.x`, `o?.a?.zz`. A string-literal computed access normalizes to dot form
/// (`o['a']` prints `o.a`), which is what node reports.
///
/// `None` for any shape this does not print faithfully — the caller then keeps
/// the bare method name it already used, so an unprinted shape is never given
/// invented text.
fn callee_text(e: &Expr) -> Option<String> {
    Some(match e {
        Expr::Ident(n) => n.clone(),
        Expr::This => "this".into(),
        Expr::Number(n) => crate::host::fmt_number(*n),
        Expr::Str(s) => format!("\"{s}\""),
        Expr::True => "true".into(),
        Expr::False => "false".into(),
        Expr::Null => "null".into(),
        Expr::Undefined => "undefined".into(),
        // V8's parser folds `-<number>` into one literal, so it prints bare.
        Expr::Unary(UnOp::Neg, inner) if matches!(**inner, Expr::Number(_)) => match **inner {
            Expr::Number(n) => crate::host::fmt_number(-n),
            _ => return None,
        },
        Expr::Regex(body, flags) => format!("/{body}/{flags}"),
        // `CallPrinter::VisitArrayLiteral`: the elements comma-joined with no
        // space, a hole empty, a spread parenthesized.
        Expr::Array(items) => {
            let parts: Option<Vec<String>> = items
                .iter()
                .map(|item| match item {
                    Expr::Hole => Some(String::new()),
                    Expr::Spread(inner) => Some(format!("(...{})", callee_text(inner)?)),
                    other => callee_text(other),
                })
                .collect();
            format!("[{}]", parts?.join(","))
        }
        // A template with no substitutions is a string literal to V8. One with
        // a single substitution prints just that substitution (`` `a${n}b` ``
        // is reported as `n`).
        Expr::Template { quasis, exprs } if exprs.is_empty() => {
            format!("\"{}\"", quasis.concat())
        }
        Expr::Template { exprs, .. } if exprs.len() == 1 => callee_text(&exprs[0])?,
        // Values V8 does not print from source: a function, arrow or class
        // literal, a `new` expression, a BigInt literal.
        Expr::Function { .. } | Expr::Class(_) | Expr::New { .. } | Expr::BigInt(_) => {
            "(intermediate value)".into()
        }
        // A conditional is three unprinted values in a row.
        Expr::Conditional { .. } => {
            "(intermediate value)(intermediate value)(intermediate value)".into()
        }
        // An assignment is reported by its TARGET: `(o.a = 1)()` is `o.a`.
        Expr::Assign { target, .. } => callee_text(target)?,
        Expr::Unary(op, inner) => {
            let op = match op {
                UnOp::Neg => "-",
                UnOp::Pos => "+",
                UnOp::Not => "!",
                UnOp::BitNot => "~",
                UnOp::TypeOf => "typeof ",
                UnOp::Void => "void ",
                UnOp::Delete => "delete ",
            };
            format!("({op}{})", callee_text(inner)?)
        }
        Expr::Update { op, prefix, target } => {
            let op = match op {
                UpdateOp::Inc => "++",
                UpdateOp::Dec => "--",
            };
            let t = callee_text(target)?;
            if *prefix {
                format!("({op}{t})")
            } else {
                format!("({t}{op})")
            }
        }
        Expr::Binary(op, l, r) => {
            let op = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Mod => "%",
                BinOp::Pow => "**",
                BinOp::Lt => "<",
                BinOp::Le => "<=",
                BinOp::Gt => ">",
                BinOp::Ge => ">=",
                BinOp::EqEqEq => "===",
                BinOp::NeEqEq => "!==",
                BinOp::EqEq => "==",
                BinOp::NeEq => "!=",
                BinOp::BitAnd => "&",
                BinOp::BitOr => "|",
                BinOp::BitXor => "^",
                BinOp::Shl => "<<",
                BinOp::Shr => ">>",
                BinOp::UShr => ">>>",
                BinOp::In => "in",
                BinOp::InstanceOf => "instanceof",
            };
            format!("({} {op} {})", callee_text(l)?, callee_text(r)?)
        }
        Expr::Logical(op, l, r) => {
            let op = match op {
                LogicalOp::And => "&&",
                LogicalOp::Or => "||",
                LogicalOp::Nullish => "??",
            };
            format!("({} {op} {})", callee_text(l)?, callee_text(r)?)
        }
        Expr::Object(props) if props.is_empty() => "{}".into(),
        // A non-empty OBJECT literal is the one shape V8 will not render from
        // source: `({a: 1})()` is `{(intermediate value)} is not a function`,
        // where an array literal or a template is printed as written. Without
        // this the message fell back to the VALUE, which renders
        // `[object Object]` — a spelling node never produces here.
        Expr::Object(_) => "{(intermediate value)}".into(),
        Expr::Member {
            object,
            property,
            optional,
            ..
        } => {
            let object = callee_text(object)?;
            match (*optional, is_private(property)) {
                (false, false) => format!("{object}.{property}"),
                (true, false) => format!("{object}?.{property}"),
                // V8 prints a private name as the key it is.
                (false, true) => format!("{object}[{property}]"),
                (true, true) => format!("{object}?.[{property}]"),
            }
        }
        Expr::Index {
            object,
            index,
            optional,
            ..
        } => {
            let obj = callee_text(object)?;
            // A string-literal key prints as a dot access whatever it spells —
            // V8 reports `o["has space"]` as `o.has space` and `o["5"]` as `o.5`.
            // A substitution-free template is a string literal too.
            let literal = match &**index {
                Expr::Str(k) => Some(k.clone()),
                Expr::Template { quasis, exprs } if exprs.is_empty() => Some(quasis.concat()),
                _ => None,
            };
            if let Some(k) = literal {
                let dot = if *optional { "?." } else { "." };
                return Some(format!("{obj}{dot}{k}"));
            }
            let idx = callee_text(index)?;
            let open = if *optional { "?.[" } else { "[" };
            format!("{obj}{open}{idx}]")
        }
        // V8 prints a call in a callee position as `f(...)`, whatever its
        // arguments were: `require('fs').nope()` reports `require(...).nope`.
        Expr::Call { func, .. } => format!("{}(...)", callee_text(func)?),
        // A one-element sequence is the parser's marker for a PARENTHESIZED
        // optional chain, which V8 does not print: `(o?.a).b()` reports
        // `(intermediate value).b`.
        Expr::Sequence(items) if items.len() == 1 => "(intermediate value)".into(),
        Expr::Sequence(items) => {
            let parts: Option<Vec<String>> = items.iter().map(callee_text).collect();
            format!("({})", parts?.join(" , "))
        }
        _ => return None,
    })
}

fn argc(n: usize) -> Result<u8, String> {
    u8::try_from(n).map_err(|_| "too many arguments (>255) for one call".to_string())
}

/// Does this expression already leave a `Value::Bool` on the stack? A condition
/// that does needs no `TRUTHY` call: `JumpIfFalse` reads the boolean directly.
///
/// The gain is one host round-trip per condition evaluation — `for (let i = 0;
/// i < n; i++)` paid it on every iteration — and it also puts the comparison
/// immediately before the jump that consumes it, which is what fusevm's block
/// JIT requires of a bool-producing op (`bool_is_consumed_in_place`).
///
/// Every arm listed here is a lowering that ends in a `Bool`: the relational
/// ops go to `Op::Num{Lt,Le,Gt,Ge}` (the numeric hook's `relational` returns a
/// Rust `bool`), the equality ops to `STRICT_EQ`/`LOOSE_EQ`, `in` to
/// `CONTAINS`, `instanceof` to `INSTANCEOF`, and `!`/`!=`/`!==` end in
/// `Op::LogNot`. Anything else — including `&&`/`||`/`??`, which evaluate to an
/// OPERAND and not to a boolean — keeps the call.
fn yields_bool(e: &Expr) -> bool {
    match e {
        Expr::True | Expr::False => true,
        Expr::Unary(UnOp::Not, _) | Expr::Unary(UnOp::Delete, _) => true,
        Expr::Binary(op, _, _) => matches!(
            op,
            BinOp::Lt
                | BinOp::Le
                | BinOp::Gt
                | BinOp::Ge
                | BinOp::EqEq
                | BinOp::NeEq
                | BinOp::EqEqEq
                | BinOp::NeEqEq
                | BinOp::In
                | BinOp::InstanceOf
        ),
        _ => false,
    }
}

impl Compiler {
    // ── emit helpers ─────────────────────────────────────────────────────
    fn name_const(&self, b: &mut ChunkBuilder, s: &str) {
        let k = b.add_constant(Value::str(s));
        b.emit(Op::LoadConst(k), 0);
    }
    fn strlit(&self, b: &mut ChunkBuilder, s: &str) {
        let k = b.add_constant(Value::str(s));
        b.emit(Op::LoadConst(k), 0);
        b.emit(Op::CallBuiltin(ops::MKSTR, 1), 0);
    }
    fn tmp_name(&mut self, tag: &str) -> String {
        let n = format!(".{tag}{}", self.tmp);
        self.tmp += 1;
        n
    }

    /// Emit MKFUNC for a compiled function template and leave the closure on the
    /// stack.
    fn emit_mkfunc(&self, b: &mut ChunkBuilder, def_id: usize) {
        b.emit(Op::LoadInt(def_id as i64), 0);
        b.emit(Op::CallBuiltin(ops::MKFUNC, 1), 0);
    }

    /// Emit the `var` hoisting for one function (or program) scope.
    ///
    /// A `var` binding exists from the moment its scope is entered, so
    /// `f(){ x; var x = 1 }` reads `undefined` where a `let` would throw. The
    /// walk therefore descends through every block, loop, `switch`, `try` and
    /// label — `var` ignores block scope — but stops at a nested function, which
    /// begins a scope of its own. Only the binding is created here; the
    /// initialiser still runs where it is written.
    ///
    /// Emitted BEFORE [`Self::hoist_funcs`] so a function declaration overwrites
    /// the `undefined` rather than the other way round, which is the order the
    /// spec instantiates them in.
    fn hoist_vars(&mut self, b: &mut ChunkBuilder, stmts: &[Stmt]) -> Result<(), String> {
        let mut names = Vec::new();
        for s in stmts {
            collect_var_names(s, &mut names);
        }
        for n in names {
            // A slotted local is its slot, which already reads `undefined`
            // before its first write, so there is no binding to create.
            if self.slot_of(&n).is_some() {
                continue;
            }
            self.name_const(b, &n);
            b.emit(Op::CallBuiltin(ops::HOIST_VAR, 1), 0);
            b.emit(Op::Pop, 0);
        }
        Ok(())
    }

    /// Declare every `let`/`const`/`class` named DIRECTLY in `stmts` as
    /// uninitialized, at the top of the scope those statements form.
    ///
    /// Without it a lexical binding simply did not exist until its declaration
    /// ran, so a read above it either found an OUTER binding of the same name —
    /// `let x = 1; { x; let x = 2 }` read `1` where node throws — or reported
    /// the name as undefined, which is the message for a typo rather than for
    /// the temporal dead zone. Nested blocks are NOT walked: each opens its own
    /// scope and hoists its own.
    fn hoist_lexical(&mut self, b: &mut ChunkBuilder, stmts: &[Stmt]) {
        for s in stmts {
            match &s.kind {
                StmtKind::Decl {
                    kind: DeclKind::Let | DeclKind::Const,
                    decls,
                } => {
                    for d in decls {
                        for name in binding_names(&d.target) {
                            self.name_const(b, &name);
                            b.emit(Op::CallBuiltin(ops::HOIST_TDZ, 1), 0);
                            b.emit(Op::Pop, 0);
                        }
                    }
                }
                StmtKind::ClassDecl(c) => {
                    if let Some(name) = &c.name {
                        self.name_const(b, name);
                        b.emit(Op::CallBuiltin(ops::HOIST_TDZ, 1), 0);
                        b.emit(Op::Pop, 0);
                    }
                }
                _ => {}
            }
        }
    }

    fn hoist_funcs(&mut self, b: &mut ChunkBuilder, stmts: &[Stmt]) -> Result<(), String> {
        self.hoist_funcs_in(b, stmts, false)
    }

    /// `in_block` marks a declaration that is nested in a BLOCK rather than at
    /// the top of a function body or script. Only that case is affected by
    /// strictness.
    fn hoist_funcs_in(
        &mut self,
        b: &mut ChunkBuilder,
        stmts: &[Stmt],
        in_block: bool,
    ) -> Result<(), String> {
        for s in stmts {
            if let StmtKind::FuncDecl {
                name,
                params,
                body,
                is_generator,
                is_async,
                span,
                ..
            } = &s.kind
            {
                let def_id = self.build_function(name, params, body, *is_generator, *is_async)?;
                self.functions[def_id].1.span = *span;
                self.emit_mkfunc(b, def_id);
                // A function declaration in a BLOCK is block-scoped (14.2.x);
                // only Annex B.3.3's sloppy-mode legacy hoists it to the
                // enclosing FUNCTION scope as well. Hoisting unconditionally
                // made `function o() { { function g() {} } return typeof g }`
                // answer `"function"` under `'use strict'`, where node says
                // `"undefined"`.
                let mode = if in_block && self.strict {
                    BindMode::Lexical
                } else {
                    BindMode::Var
                };
                self.declare_as(b, &Expr::Ident(name.clone()), mode);
            }
        }
        Ok(())
    }

    fn compile_stmts(&mut self, b: &mut ChunkBuilder, stmts: &[Stmt]) -> Result<(), String> {
        for s in stmts {
            self.compile_stmt(b, s)?;
        }
        Ok(())
    }

    fn compile_stmt(&mut self, b: &mut ChunkBuilder, s: &Stmt) -> Result<(), String> {
        let start = b.current_pos();
        let r = self.compile_stmt_kind(b, s);
        self.mark_pos(b, start, s.pos, PosScope::Statement);
        r
    }

    fn compile_stmt_kind(&mut self, b: &mut ChunkBuilder, s: &Stmt) -> Result<(), String> {
        if self.debug && s.line != 0 {
            b.emit(Op::LoadInt(s.line as i64), 0);
            b.emit(Op::CallBuiltin(ops::DBG_LINE, 1), 0);
            b.emit(Op::Pop, 0);
        }
        match &s.kind {
            StmtKind::Expr(e) => {
                self.compile_expr(b, e)?;
                if self.completion {
                    let slot = self.cslot();
                    self.name_const(b, &slot);
                    b.emit(Op::Swap, 0);
                    b.emit(Op::CallBuiltin(ops::SETLOCAL, 2), 0);
                }
                b.emit(Op::Pop, 0);
            }
            StmtKind::Empty => {}
            StmtKind::FuncDecl { .. } => {} // hoisted at block entry
            // `esm::lower` replaces module declarations before compilation; one
            // reaching here is an `import`/`export` outside module code.
            StmtKind::Import(_) => {
                return Err("SyntaxError: Cannot use import statement outside a module".to_string())
            }
            StmtKind::Export(_) => return Err("SyntaxError: Unexpected token 'export'".to_string()),
            StmtKind::ClassDecl(node) => {
                self.compile_class(b, node)?;
                // Bind the class to its name in the current scope.
                if let Some(name) = &node.name {
                    self.declare(b, &Expr::Ident(name.clone()));
                } else {
                    b.emit(Op::Pop, 0);
                }
            }
            StmtKind::Decl { kind, decls } => {
                let mode = bind_mode(*kind);
                for d in decls {
                    // `var x;` with no initialiser names a binding that scope
                    // entry already created, and must NOT reset it — in
                    // `function f(a) { var a; }` the parameter stands.
                    if d.init.is_none() && *kind == DeclKind::Var {
                        continue;
                    }
                    match &d.init {
                        Some(v) => {
                            self.compile_expr(b, v)?;
                            // Name inference: `const f = () => {}` / `= function(){}`
                            // / `= class {}` gives the function/class the name `f`.
                            if let Expr::Ident(name) = &d.target {
                                self.infer_name(b, v, name);
                            }
                        }
                        None => {
                            b.emit(Op::LoadUndef, 0);
                        }
                    }
                    // 13.3.1.1: a `var`/`let`/`const` may not BIND `eval` or
                    // `arguments` in strict code.
                    if self.strict {
                        for n in binding_names(&d.target) {
                            if RESERVED_IN_STRICT.contains(&n.as_str()) {
                                return Err(strict_reserved_error());
                            }
                        }
                    }
                    self.destructure_src = d.init.as_ref().and_then(destructure_source_text);
                    self.destructure_is_decl = true;
                    let r = self.compile_bind(b, &d.target, mode);
                    self.destructure_src = None;
                    self.destructure_is_decl = false;
                    r?;
                }
            }
            StmtKind::Block(body) => {
                // A block that declares nothing lexical has nothing to put in a
                // scope, and opening one costs an `EnvData` allocation and free
                // every time control enters the block — once per iteration when
                // the block is a loop body, which is where most of them are.
                let scoped = crate::capture::block_needs_scope(body);
                if scoped {
                    self.emit_push_scope(b);
                }
                self.hoist_lexical(b, body);
                self.hoist_funcs_in(b, body, true)?;
                self.compile_stmts(b, body)?;
                if scoped {
                    self.emit_pop_scope(b);
                }
            }
            StmtKind::If { test, cons, alt } => {
                self.reset_completion(b);
                self.compile_if(b, test, cons, alt)?
            }
            StmtKind::While { test, body } => {
                self.reset_completion(b);
                self.compile_while(b, test, body)?
            }
            StmtKind::With { object, body } => {
                self.reset_completion(b);
                self.compile_expr(b, object)?;
                b.emit(Op::CallBuiltin(ops::WITH_PUSH, 1), 0);
                b.emit(Op::Pop, 0);
                self.scope_depth += 1;
                self.with_depth += 1;
                let r = self.compile_stmt(b, body);
                self.with_depth -= 1;
                r?;
                self.emit_pop_scope(b);
            }
            StmtKind::DoWhile { body, test } => {
                self.reset_completion(b);
                self.compile_do_while(b, body, test)?
            }
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => {
                self.reset_completion(b);
                self.compile_for(b, init, test, update, body)?
            }
            StmtKind::ForOf {
                decl_kind,
                target,
                iter,
                body,
                is_await,
            } => {
                self.reset_completion(b);
                let mode = decl_kind.map(bind_mode).unwrap_or(BindMode::Assign);
                if *is_await {
                    self.compile_for_await(b, mode, target, iter, body)?
                } else {
                    self.compile_for_of(b, mode, target, iter, body)?
                }
            }
            StmtKind::ForIn {
                decl_kind,
                target,
                object,
                body,
            } => {
                self.reset_completion(b);
                let mode = decl_kind.map(bind_mode).unwrap_or(BindMode::Assign);
                self.compile_for_in(b, mode, target, object, body)?
            }
            StmtKind::Switch { disc, cases } => {
                self.reset_completion(b);
                self.compile_switch(b, disc, cases)?
            }
            StmtKind::Return(e) => {
                match e {
                    Some(e) => self.compile_expr(b, e)?,
                    None => {
                        b.emit(Op::LoadUndef, 0);
                    }
                }
                // A `return` out of a `for…of` is an abrupt completion, and
                // 7.4.9 `IteratorClose` runs the iterator's `return` for it —
                // which is what makes a generator's `finally` run. `break` and
                // `continue` already closed theirs; a `return` walked away and
                // left the iterator suspended forever.
                self.emit_close_iters_under_value(b);
                b.emit(Op::CallBuiltin(ops::SIG_RETURN, 1), 0);
            }
            StmtKind::Labeled { label, body } => self.compile_labeled(b, label, body)?,
            StmtKind::Break(label) => {
                let idx = match label {
                    // `break outer`: the nearest enclosing context carrying that label.
                    Some(name) => self
                        .loops
                        .iter()
                        .rposition(|c| c.label.as_deref() == Some(name.as_str()))
                        .ok_or_else(|| format!("SyntaxError: Undefined label '{name}'"))?,
                    None => self
                        .loops
                        .len()
                        .checked_sub(1)
                        .ok_or("SyntaxError: Illegal break statement")?,
                };
                if idx >= self.chunk_loop_base {
                    self.emit_unwind_scopes(b, self.loops[idx].break_depth);
                    self.emit_close_iters(b, self.loops[idx].iter_depth);
                    let j = b.emit(Op::Jump(0), 0);
                    self.loops[idx].breaks.push(j);
                } else {
                    self.reset_completion_for_finalizer_exit(b);
                    self.emit_signal_jump(b, ops::SIG_BREAK, label.as_deref());
                }
            }
            StmtKind::Continue(label) => {
                let idx = match label {
                    // `continue outer`: the labeled loop (a label on a non-loop
                    // cannot catch `continue`).
                    Some(name) => self
                        .loops
                        .iter()
                        .rposition(|c| {
                            c.catches_continue && c.label.as_deref() == Some(name.as_str())
                        })
                        .ok_or_else(|| {
                            // A label that exists but names a non-loop is a different
                            // error from one that does not exist.
                            if self.loops.iter().any(|c| c.label.as_deref() == Some(name.as_str())) {
                                format!(
                                    "SyntaxError: Illegal continue statement: '{name}' does not denote an iteration statement"
                                )
                            } else {
                                format!("SyntaxError: Undefined label '{name}'")
                            }
                        })?,
                    None => self
                        .loops
                        .iter()
                        .rposition(|c| c.catches_continue)
                        .ok_or("SyntaxError: Illegal continue statement: no surrounding iteration statement")?,
                };
                if idx >= self.chunk_loop_base {
                    self.emit_unwind_scopes(b, self.loops[idx].continue_depth);
                    self.emit_close_iters(b, self.loops[idx].iter_depth);
                    let j = b.emit(Op::Jump(0), 0);
                    self.loops[idx].continues.push(j);
                } else {
                    self.reset_completion_for_finalizer_exit(b);
                    self.emit_signal_jump(b, ops::SIG_CONTINUE, label.as_deref());
                }
            }
            StmtKind::Throw(e) => {
                self.compile_expr(b, e)?;
                b.emit(Op::CallBuiltin(ops::THROW, 1), 0);
            }
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => {
                self.reset_completion(b);
                self.compile_try(b, block, handler, finalizer)?
            }
        }
        Ok(())
    }

    // ── binding / assignment ─────────────────────────────────────────────
    /// Store the value on top of the stack into `target`. `declare` chooses
    /// `DECLARE` (new binding) vs `SETLOCAL` (existing binding / global).
    fn compile_bind(
        &mut self,
        b: &mut ChunkBuilder,
        target: &Expr,
        declare: BindMode,
    ) -> Result<(), String> {
        // A DESTRUCTURING target named `eval` or `arguments` is refused in
        // strict code too, with its own wording — `({ a: eval } = {})` slipped
        // past the assignment check because it never builds an `Expr::Assign`.
        if self.strict {
            if let Expr::Ident(n) = target {
                if declare == BindMode::Assign && RESERVED_IN_STRICT.contains(&n.as_str()) {
                    return Err("SyntaxError: Invalid destructuring assignment target".to_string());
                }
            }
        }
        match target {
            Expr::Ident(_) => {
                if declare == BindMode::Assign {
                    self.store_simple(b, target)?;
                } else {
                    self.declare_as(b, target, declare);
                }
            }
            Expr::Member { .. } | Expr::Index { .. } => {
                self.store_simple(b, target)?;
            }
            Expr::Array(items) => self.destructure_array(b, items, declare)?,
            Expr::Object(props) => self.destructure_object(b, props, declare)?,
            Expr::Assign { target, value, .. } => {
                // Pattern element with a default: use it when TOS is undefined.
                b.emit(Op::Dup, 0);
                b.emit(Op::LoadUndef, 0);
                b.emit(Op::CallBuiltin(ops::STRICT_EQ, 2), 0);
                let jf = b.emit(Op::JumpIfFalse(0), 0);
                b.emit(Op::Pop, 0); // drop the undefined
                self.compile_expr(b, value)?;
                // 8.6.3 / 14.3.3: a destructuring default whose target is a
                // single binding identifier names an anonymous function after
                // it — `const {a = function(){}} = {}` gives `a.name === "a"`.
                if let Expr::Ident(n) = &**target {
                    self.infer_name(b, value, n);
                }
                let end = b.current_pos();
                b.patch_jump(jf, end);
                self.compile_bind(b, target, declare)?;
            }
            _ => return Err("SyntaxError: Invalid destructuring assignment target".into()),
        }
        Ok(())
    }

    /// Emit a `DECLARE` of a simple name binding, consuming TOS value.
    fn declare(&self, b: &mut ChunkBuilder, target: &Expr) {
        self.declare_as(b, target, BindMode::Lexical);
    }

    /// Emit the declaration op matching `mode`: block-scoped for `let`/`const`,
    /// function-scoped for `var` and hoisted function declarations.
    fn declare_as(&self, b: &mut ChunkBuilder, target: &Expr, mode: BindMode) {
        if let Expr::Ident(n) = target {
            // A slotted local has no scope entry to declare into: the binding IS
            // the store.
            if let Some(slot) = self.slot_of(n) {
                b.emit(Op::SetSlot(slot), 0);
                return;
            }
            // `var x = v` inside `with` is a PutValue on the resolved reference
            // (14.3.2.1): the object may supply `x`. The binding itself was
            // created when the function was entered.
            let op = match mode {
                BindMode::Var if self.with_depth > 0 => ops::WITH_SET,
                BindMode::Var => ops::DECLARE_VAR,
                BindMode::Const => ops::DECLARE_CONST,
                _ => ops::DECLARE,
            };
            self.name_const(b, n);
            b.emit(Op::Swap, 0);
            b.emit(Op::CallBuiltin(op, 2), 0);
            b.emit(Op::Pop, 0);
        }
    }

    /// Emit `throw new TypeError("Assignment to constant variable.")`.
    ///
    /// A store to a `const` is a RUNTIME error, not a parse error — the spec
    /// puts it in SetMutableBinding (8.5.2), so `try { const c=1; c=2 } catch {}`
    /// has to catch it. Emitting the throw in place of the store gives exactly
    /// that, and costs nothing for every store that is not to a const.
    fn throw_const_assignment(&mut self, b: &mut ChunkBuilder) {
        self.throw_error(b, "TypeError", "Assignment to constant variable.");
    }

    /// Bind the value on TOS to a `for-in`/`for-of` head target. Only the
    /// assignment form (`for (x of …)`) has a target that can be wrong: a
    /// non-reference is an early SyntaxError, and a CALL is evaluated and then
    /// refused at run time (B.3.6), once the loop has produced a value.
    fn bind_loop_target(
        &mut self,
        b: &mut ChunkBuilder,
        target: &Expr,
        declare: BindMode,
    ) -> Result<(), String> {
        const MSG: &str = "Invalid left-hand side in for-loop";
        if matches!(declare, BindMode::Assign) {
            match target {
                Expr::Ident(_)
                | Expr::Member { .. }
                | Expr::Index { .. }
                | Expr::Array(_)
                | Expr::Object(_)
                    if !Self::spine_has_optional(target) => {}
                Expr::Call { .. } if !Self::spine_has_optional(target) => {
                    b.emit(Op::Pop, 0); // the iteration value
                    self.compile_expr(b, target)?;
                    b.emit(Op::Pop, 0);
                    self.throw_error(b, "ReferenceError", MSG);
                    return Ok(());
                }
                _ => return Err(format!("SyntaxError: {MSG}")),
            }
        } else {
            self.destructure_src = Some(".for".into());
        }
        let r = self.compile_bind(b, target, declare);
        self.destructure_src = None;
        r
    }

    /// Emit `throw new <ctor>(<message>)` in place.
    fn throw_error(&mut self, b: &mut ChunkBuilder, ctor: &str, message: &str) {
        let e = Expr::New {
            callee: Box::new(Expr::Ident(ctor.into())),
            args: vec![Expr::Str(message.into())],
            pos: 0,
        };
        // `New` of a known builtin with a literal argument cannot fail to
        // compile, so the error path is unreachable rather than swallowed.
        if self.compile_expr(b, &e).is_ok() {
            b.emit(Op::CallBuiltin(ops::THROW, 1), 0);
        }
    }

    /// 13.15.1 / 13.4.1: whether `target` may be assigned or updated.
    ///
    /// A non-reference target (`1 = 2`, `a + b = 1`, `x?.y = 1`) is an early
    /// SyntaxError. A CALL is the one web-compat exception (B.3.6): it parses,
    /// is evaluated, and only then throws a ReferenceError, so it is lowered
    /// here as call, pop, throw. `Ok(true)` means the throw was emitted and the
    /// caller must not store; `patterns` admits `[a] = …` / `{a} = …`.
    fn reject_bad_target(
        &mut self,
        b: &mut ChunkBuilder,
        target: &Expr,
        patterns: bool,
        message: &str,
    ) -> Result<bool, String> {
        let syntax_error = || Err(format!("SyntaxError: {message}"));
        match target {
            Expr::Ident(_) | Expr::Member { .. } | Expr::Index { .. }
                if Self::spine_has_optional(target) =>
            {
                syntax_error()
            }
            Expr::Ident(_) | Expr::Member { .. } | Expr::Index { .. } => Ok(false),
            Expr::Array(_) | Expr::Object(_) if patterns => Ok(false),
            Expr::Call { .. } if !Self::spine_has_optional(target) => {
                self.compile_expr(b, target)?;
                b.emit(Op::Pop, 0);
                self.throw_error(b, "ReferenceError", message);
                Ok(true)
            }
            _ => syntax_error(),
        }
    }

    /// Store TOS into an lvalue (Ident/Member/Index), leaving nothing.
    fn store_simple(&mut self, b: &mut ChunkBuilder, target: &Expr) -> Result<(), String> {
        match target {
            Expr::Ident(n) => {
                // A slotted binding never reaches the host's scope chain, so the
                // host's immutable-binding check cannot see it. The slot plan is
                // exact about which names are const (one declaration per name,
                // unreachable from another chunk, simple identifiers only), so
                // the store is rejected here instead — at run time, as the spec
                // requires, since `try { const c=1; c=2 } catch {}` must CATCH
                // this rather than fail to parse.
                if self.slots.consts.contains(n) {
                    b.emit(Op::Pop, 0); // drop the value that will never be stored
                    self.throw_const_assignment(b);
                    return Ok(());
                }
                if let Some(slot) = self.slot_of(n) {
                    b.emit(Op::SetSlot(slot), 0);
                    return Ok(());
                }
                self.name_const(b, n);
                b.emit(Op::Swap, 0);
                // `PutValue` (6.2.5.6) on an unresolvable reference: strict code
                // throws `ReferenceError`, sloppy code creates a global.
                let op = match (self.with_depth > 0, self.strict) {
                    (true, true) => ops::WITH_SET_STRICT,
                    (true, false) => ops::WITH_SET,
                    (false, true) => ops::SETLOCAL_STRICT,
                    (false, false) => ops::SETLOCAL,
                };
                b.emit(Op::CallBuiltin(op, 2), 0);
                b.emit(Op::Pop, 0);
            }
            // `super.x = v` / `super[k] = v`: the parent chain's setter, else a
            // data write on `this` — never a write to the `super` object.
            Expr::Member {
                object, property, ..
            } if matches!(**object, Expr::Super) => {
                self.name_const(b, property); // [value, name]
                b.emit(Op::Swap, 0); // [name, value]
                b.emit(Op::CallBuiltin(ops::SUPER_SET, 2), 0);
                b.emit(Op::Pop, 0);
            }
            Expr::Index { object, index, .. } if matches!(**object, Expr::Super) => {
                self.compile_expr(b, index)?; // [value, key]
                b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0);
                b.emit(Op::Swap, 0); // [key, value]
                b.emit(Op::CallBuiltin(ops::SUPER_SET, 2), 0);
                b.emit(Op::Pop, 0);
            }
            Expr::Member {
                object, property, ..
            } => {
                self.compile_expr(b, object)?; // [value, recv]
                let (_, set) = self.emit_property_name(b, property); // [value, recv, name]
                b.emit(Op::Rot, 0); // [recv, name, value]
                b.emit(Op::CallBuiltin(set, 3), 0);
                b.emit(Op::Pop, 0);
            }
            Expr::Index { object, index, .. } => {
                self.compile_expr(b, object)?; // [value, recv]
                self.compile_expr(b, index)?; // [value, recv, idx]
                b.emit(Op::Rot, 0); // [recv, idx, value]
                b.emit(Op::CallBuiltin(ops::SETITEM, 3), 0);
                b.emit(Op::Pop, 0);
            }
            _ => return Err("SyntaxError: Invalid destructuring assignment target".into()),
        }
        Ok(())
    }

    fn destructure_array(
        &mut self,
        b: &mut ChunkBuilder,
        items: &[Expr],
        declare: BindMode,
    ) -> Result<(), String> {
        let star_idx = items
            .iter()
            .position(|e| matches!(e, Expr::Spread(_)))
            .map(|i| i as i64)
            .unwrap_or(-1);
        // 13.15.5.2 / 14.3.3: a rest element is the LAST element of a pattern.
        if star_idx >= 0 && star_idx as usize + 1 != items.len() {
            return Err("SyntaxError: Rest element must be last element".to_string());
        }
        b.emit(Op::LoadInt(items.len() as i64), 0);
        b.emit(Op::LoadInt(star_idx), 0);
        let at = b.current_pos();
        b.emit(Op::CallBuiltin(ops::UNPACK, 3), 0); // pushes items[0]..items[n-1], items[0] on top
                                                    // Destructuring a non-iterable names the SOURCE the same way `for-of`
                                                    // does: `const [x] = a` reports `a is not iterable`. The text is the one
                                                    // the object-pattern error already carries; a synthesized `.param<n>`
                                                    // slot has no source spelling and is skipped.
                                                    // …and only for a plain IDENTIFIER source. Node reports the TYPE for
                                                    // every other shape — a member, an index, a call, a nested pattern —
                                                    // even though the text exists, so recording one there would name an
                                                    // expression node never names.
        if let Some(src) = self
            .destructure_src
            .clone()
            .filter(|_| self.destructure_is_decl)
            .filter(|t| !t.starts_with('.'))
            .filter(|t| {
                t.starts_with('{')
                    || t.chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
            })
        {
            self.call_sites.push((at, src));
        }
        // A pattern nested in this one has no source expression.
        self.destructure_src = None;
        for it in items {
            match it {
                // An elided target position (`const [a, , b] = xs`) still
                // consumes its unpacked value; nothing is bound to it.
                Expr::Hole | Expr::Undefined => {
                    b.emit(Op::Pop, 0);
                }
                Expr::Spread(inner) => self.compile_bind(b, inner, declare)?,
                _ => self.compile_bind(b, it, declare)?,
            }
        }
        Ok(())
    }

    fn destructure_object(
        &mut self,
        b: &mut ChunkBuilder,
        props: &[Prop],
        declare: BindMode,
    ) -> Result<(), String> {
        if props
            .iter()
            .rposition(|p| matches!(p, Prop::Spread(_)))
            .is_some_and(|i| i + 1 != props.len())
        {
            return Err("SyntaxError: Rest element must be last element".to_string());
        }
        // A NULLISH source: node names the pattern's first property and the
        // source expression rather than reporting the property read that failed.
        // Which of the two wordings it uses is decided by that first element —
        // a plain property names itself, a rest / computed key / empty pattern
        // does not, and one carrying a DEFAULT falls through to the ordinary
        // read error because the default is what reads it.
        let src = self.destructure_src.take();
        let first = match props.first() {
            Some(Prop::KeyValue {
                key: Expr::Str(k),
                value,
                computed: false,
            }) if !matches!(value, Expr::Assign { .. }) => Some(k.as_str()),
            // A COMPUTED first key names nothing — evaluating it is what
            // would fail — and neither does a rest or an empty pattern.
            None | Some(Prop::Spread(_)) | Some(Prop::KeyValue { computed: true, .. }) => None,
            // A first property carrying a DEFAULT falls through: the default
            // is what performs the read, so node reports the read.
            _ => return self.destructure_object_body(b, props, declare),
        };
        // A nested pattern names no source, and reading its first key reports
        // the failure — unless it has no key to read.
        if src.is_some() || matches!(props.first(), None | Some(Prop::Spread(_))) {
            self.emit_destructure_guard(b, src.as_deref(), first);
        }
        self.destructure_object_body(b, props, declare)
    }

    /// `throw new TypeError(…)` when TOS is nullish, leaving TOS untouched
    /// otherwise. A parameter has no source text, so V8 shows its value.
    fn emit_destructure_guard(
        &mut self,
        b: &mut ChunkBuilder,
        src: Option<&str>,
        first: Option<&str>,
    ) {
        for (is_null, word) in [(true, "null"), (false, "undefined")] {
            b.emit(Op::Dup, 0);
            if is_null {
                b.emit(Op::CallBuiltin(ops::LOAD_NULL, 0), 0);
            } else {
                b.emit(Op::LoadUndef, 0);
            }
            b.emit(Op::CallBuiltin(ops::STRICT_EQ, 2), 0);
            let ok = b.emit(Op::JumpIfFalse(0), 0);
            let src = src.map(|s| match s {
                _ if s.starts_with(PARAM_SLOT) && is_null => "object null",
                _ if s.starts_with(PARAM_SLOT) => "undefined",
                _ if s.starts_with(DEFAULTED_PARAM_SLOT) => {
                    "(intermediate value)(intermediate value)(intermediate value)"
                }
                _ => s,
            });
            let msg = match (src, first) {
                (Some(src), Some(k)) => {
                    format!("Cannot destructure property '{k}' of '{src}' as it is {word}.")
                }
                (Some(src), None) => format!("Cannot destructure '{src}' as it is {word}."),
                (None, _) => format!("Cannot read properties of {word}"),
            };
            // A real `TypeError` instance, not a bare string — the handler
            // reads `e.constructor.name` and `e.stack`.
            let e = Expr::New {
                callee: Box::new(Expr::Ident("TypeError".into())),
                args: vec![Expr::Str(msg)],
                pos: 0,
            };
            if self.compile_expr(b, &e).is_ok() {
                b.emit(Op::CallBuiltin(ops::THROW, 1), 0);
            }
            let end = b.current_pos();
            b.patch_jump(ok, end);
        }
    }

    fn destructure_object_body(
        &mut self,
        b: &mut ChunkBuilder,
        props: &[Prop],
        declare: BindMode,
    ) -> Result<(), String> {
        // Object value on TOS; keep it, read each key, bind, then drop.
        let obj_tmp = self.tmp_name("destr");
        self.name_const(b, &obj_tmp);
        b.emit(Op::Swap, 0);
        b.emit(Op::CallBuiltin(ops::DECLARE, 2), 0);
        b.emit(Op::Pop, 0);
        // The keys a `...rest` must EXCLUDE. A statically-spelled key is known
        // here; a computed one (`{ [k]: v, ...rest }`) is only a value at run
        // time, and only collecting the static ones left every computed key in
        // the rest object — `const { [k]: y, ...r } = { a: 1, b: 2 }` with
        // `k === 'b'` put `b` in BOTH `y` and `r`.
        //
        // A computed key must still be evaluated exactly once, so its value is
        // stashed in a temporary as it is computed and the rest reads that
        // temporary rather than re-running the expression.
        enum Excl {
            Static(String),
            Computed(String),
        }
        let has_rest = props.iter().any(|p| matches!(p, Prop::Spread(_)));
        let mut named: Vec<Excl> = Vec::new();
        for p in props {
            match p {
                Prop::KeyValue { key, value, .. } => {
                    // Load obj, read key.
                    self.load_local(b, &obj_tmp);
                    self.compile_expr(b, key)?; // [obj, key]
                    match key {
                        Expr::Str(s) => named.push(Excl::Static(s.clone())),
                        // Only worth a temporary when a rest will read it.
                        _ if has_rest => {
                            let t = self.tmp_name("destrkey");
                            b.emit(Op::Dup, 0); // [obj, key, key]
                            self.name_const(b, &t); // [obj, key, key, name]
                            b.emit(Op::Swap, 0); // [obj, key, name, key]
                            b.emit(Op::CallBuiltin(ops::DECLARE, 2), 0); // [obj, key, _]
                            b.emit(Op::Pop, 0); // [obj, key]
                            named.push(Excl::Computed(t));
                        }
                        _ => {}
                    }
                    b.emit(Op::CallBuiltin(ops::GETITEM, 2), 0); // [value]
                    self.compile_bind(b, value, declare)?;
                }
                Prop::Spread(target) => {
                    self.load_local(b, &obj_tmp);
                    for k in &named {
                        match k {
                            Excl::Static(s) => self.strlit(b, s),
                            Excl::Computed(t) => self.load_local(b, t),
                        }
                    }
                    b.emit(Op::CallBuiltin(ops::MKARR, argc(named.len())?), 0);
                    b.emit(Op::CallBuiltin(ops::OBJ_REST, 2), 0); // [rest_object]
                    self.compile_bind(b, target, declare)?;
                }
                // Accessors never appear in a destructuring pattern.
                Prop::Accessor { .. } => {}
            }
        }
        Ok(())
    }

    fn load_local(&self, b: &mut ChunkBuilder, name: &str) {
        if let Some(slot) = self.slot_of(name) {
            b.emit(Op::GetSlot(slot), 0);
            return;
        }
        self.name_const(b, name);
        let op = if self.with_depth > 0 {
            ops::WITH_GET
        } else {
            ops::GETLOCAL
        };
        b.emit(Op::CallBuiltin(op, 1), 0);
    }

    /// The frame slot holding `name` in the chunk being emitted, if it has one.
    fn slot_of(&self, name: &str) -> Option<u16> {
        self.slots.table.get(name).copied()
    }

    /// The slot for `name` if it also provably holds a Number, so `++`/`--` can
    /// be a native add rather than a `NUM_STEP` round-trip through the host.
    fn numeric_slot_of(&self, name: &str) -> Option<u16> {
        self.slots
            .numeric
            .contains(name)
            .then(|| self.slot_of(name))
            .flatten()
    }

    // ── control flow ─────────────────────────────────────────────────────
    fn compile_condition(&mut self, b: &mut ChunkBuilder, e: &Expr) -> Result<(), String> {
        self.compile_expr(b, e)?;
        if !yields_bool(e) {
            b.emit(Op::CallBuiltin(ops::TRUTHY, 1), 0);
        }
        Ok(())
    }

    fn compile_if(
        &mut self,
        b: &mut ChunkBuilder,
        test: &Expr,
        cons: &Stmt,
        alt: &Option<Box<Stmt>>,
    ) -> Result<(), String> {
        self.compile_condition(b, test)?;
        let jfalse = b.emit(Op::JumpIfFalse(0), 0);
        self.compile_stmt(b, cons)?;
        if let Some(alt) = alt {
            let jend = b.emit(Op::Jump(0), 0);
            let else_start = b.current_pos();
            b.patch_jump(jfalse, else_start);
            self.compile_stmt(b, alt)?;
            let end = b.current_pos();
            b.patch_jump(jend, end);
        } else {
            let end = b.current_pos();
            b.patch_jump(jfalse, end);
        }
        Ok(())
    }

    /// `label: stmt`. If the body is a loop, the label rides into that loop's
    /// `LoopCtx` (so labeled `break`/`continue` target it); otherwise a break-only
    /// context spans the body so `break label` can jump past it.
    fn compile_labeled(
        &mut self,
        b: &mut ChunkBuilder,
        label: &str,
        body: &Stmt,
    ) -> Result<(), String> {
        if matches!(
            body.kind,
            StmtKind::While { .. }
                | StmtKind::DoWhile { .. }
                | StmtKind::For { .. }
                | StmtKind::ForOf { .. }
                | StmtKind::ForIn { .. }
        ) {
            self.pending_label = Some(label.to_string());
            self.compile_stmt(b, body)?;
            // The loop claimed it; clear any residue defensively.
            self.pending_label = None;
        } else {
            self.loops.push(LoopCtx {
                breaks: Vec::new(),
                continues: Vec::new(),
                break_depth: self.scope_depth,
                continue_depth: self.scope_depth,
                iter_depth: self.iter_depth,
                catches_continue: false,
                label: Some(label.to_string()),
            });
            self.compile_stmt(b, body)?;
            let ctx = self.loops.pop().unwrap();
            let end = b.current_pos();
            for br in ctx.breaks {
                b.patch_jump(br, end);
            }
            self.redispatch_after_loop(b);
        }
        Ok(())
    }

    /// After a loop/switch exits, a signal raised deeper in this chunk may still be
    /// pending (a LABELED `break`/`continue` for an OUTER loop). Re-dispatch it one
    /// level out. Emitted only when this chunk actually raises signals.
    fn redispatch_after_loop(&mut self, b: &mut ChunkBuilder) {
        if self.chunk_signals {
            self.emit_signal_dispatch(b);
        }
    }

    /// `while (test) body`, lowered ROTATED: the test is emitted once as an entry
    /// guard and once at the bottom, so the loop closes with a CONDITIONAL
    /// backward branch rather than an unconditional `Jump` back to a test at the
    /// top.
    ///
    /// That shape is what fusevm's tracing JIT needs — it only closes a trace on
    /// a conditional backward branch. Emitted the other way, `--tiers` reported
    /// `trace-eligible=true traced=false` and `reaches native code false` for
    /// every `for` and `while` this frontend produced, while the same arithmetic
    /// written as `do { … } while (…)` — the one loop form that already ended in
    /// a conditional branch — reported `traced=true`. Measured on a debug build:
    /// `for (let i = 0; i < 3000000; i++) s += i` took 5.76s of user CPU
    /// unrotated and 0.02s rotated.
    ///
    /// Evaluation order and count are unchanged: a top-test loop runs the test
    /// `n + 1` times for `n` iterations, and so does this — one entry test, then
    /// one after each pass. Rotation costs one copy of the condition's code and
    /// saves one jump per iteration.
    fn compile_while(
        &mut self,
        b: &mut ChunkBuilder,
        test: &Expr,
        body: &Stmt,
    ) -> Result<(), String> {
        self.compile_condition(b, test)?;
        let jfalse = b.emit(Op::JumpIfFalse(0), 0);
        let top = b.current_pos();
        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
            break_depth: self.scope_depth,
            continue_depth: self.scope_depth,
            iter_depth: self.iter_depth,
            catches_continue: true,
            label: self.pending_label.take(),
        });
        self.compile_stmt(b, body)?;
        // `continue` re-tests the condition, which is now the BOTTOM copy of it.
        let cont_target = b.current_pos();
        self.compile_condition(b, test)?;
        b.emit(Op::JumpIfTrue(top), 0);
        let ctx = self.loops.pop().unwrap();
        for c in ctx.continues {
            b.patch_jump(c, cont_target);
        }
        let end = b.current_pos();
        b.patch_jump(jfalse, end);
        for br in ctx.breaks {
            b.patch_jump(br, end);
        }
        self.redispatch_after_loop(b);
        Ok(())
    }

    fn compile_do_while(
        &mut self,
        b: &mut ChunkBuilder,
        body: &Stmt,
        test: &Expr,
    ) -> Result<(), String> {
        let start = b.current_pos();
        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
            break_depth: self.scope_depth,
            continue_depth: self.scope_depth,
            iter_depth: self.iter_depth,
            catches_continue: true,
            label: self.pending_label.take(),
        });
        self.compile_stmt(b, body)?;
        let cont_target = b.current_pos();
        self.compile_condition(b, test)?;
        b.emit(Op::JumpIfTrue(start), 0);
        let ctx = self.loops.pop().unwrap();
        for c in ctx.continues {
            b.patch_jump(c, cont_target);
        }
        let end = b.current_pos();
        for br in ctx.breaks {
            b.patch_jump(br, end);
        }
        self.redispatch_after_loop(b);
        Ok(())
    }

    fn compile_for(
        &mut self,
        b: &mut ChunkBuilder,
        init: &Option<Box<Stmt>>,
        test: &Option<Expr>,
        update: &Option<Expr>,
        body: &Stmt,
    ) -> Result<(), String> {
        // A `let`/`const` head is scoped to the loop AND re-bound per iteration, so
        // a closure made in one pass keeps that pass's value (ForBodyEvaluation's
        // CreatePerIterationEnvironment). A `var` head belongs to the function.
        let lexical_head = matches!(
            init.as_deref(),
            Some(Stmt {
                kind: StmtKind::Decl {
                    kind: DeclKind::Let | DeclKind::Const,
                    ..
                },
                ..
            })
        );
        // The loop's own scope is not optional — it is what keeps `let i` from
        // leaking past the loop or clobbering an outer `i`. The per-iteration
        // COPY of that scope is: only code that can CAPTURE a binding can tell
        // one copy per pass from one binding mutated in place, and the copy is a
        // whole-scope clone every iteration. A 5M-iteration counting loop spent
        // 17% of its samples cloning scopes that nothing could observe.
        let per_iteration = lexical_head;
        let copy_per_iteration = lexical_head
            && (crate::capture::stmt_captures(body)
                || init.as_deref().is_some_and(crate::capture::stmt_captures)
                || test.as_ref().is_some_and(crate::capture::expr_captures)
                || update.as_ref().is_some_and(crate::capture::expr_captures));
        if per_iteration {
            self.emit_push_scope(b);
            // The head's own bindings are in scope — and in their dead zone —
            // for the head itself: `for (let i = i; …)` is a ReferenceError.
            if let Some(init) = init.as_deref() {
                self.hoist_lexical(b, std::slice::from_ref(init));
            }
        }
        if let Some(init) = init {
            self.compile_stmt(b, init)?;
        }
        if copy_per_iteration {
            self.emit_copy_scope(b);
        }
        // Rotated, for the reason `compile_while` documents: the test as an entry
        // guard plus a conditional backward branch at the bottom.
        let jfalse = match test {
            Some(t) => {
                self.compile_condition(b, t)?;
                Some(b.emit(Op::JumpIfFalse(0), 0))
            }
            None => None,
        };
        let top = b.current_pos();
        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
            break_depth: self.scope_depth,
            continue_depth: self.scope_depth,
            iter_depth: self.iter_depth,
            catches_continue: true,
            label: self.pending_label.take(),
        });
        self.compile_stmt(b, body)?;
        let cont_target = b.current_pos();
        if copy_per_iteration {
            // Fresh copy BEFORE the update, so the update advances the NEXT pass's
            // binding and the one just captured keeps this pass's value.
            self.emit_copy_scope(b);
        }
        if let Some(u) = update {
            self.compile_expr(b, u)?;
            b.emit(Op::Pop, 0);
        }
        match test {
            Some(t) => {
                self.compile_condition(b, t)?;
                b.emit(Op::JumpIfTrue(top), 0);
            }
            // `for (;;)` has no test to branch on, so the back edge is a
            // constant-true CONDITIONAL branch rather than an unconditional
            // `Jump`. The distinction is not cosmetic: fusevm's trace compiler
            // only ever installs a trace closed by `JumpIfTrue`/`JumpIfFalse`
            // and silently declines an `Op::Jump` close, so `for (;;)` stayed
            // interpreted while the identical `while (true)` — which already
            // emitted `LoadTrue; JumpIfTrue` — reached native code. Measured on
            // a debug build, 3M iterations of `s += i`: 4.26s against 0.02s.
            None => {
                b.emit(Op::LoadTrue, 0);
                b.emit(Op::JumpIfTrue(top), 0);
            }
        }
        let ctx = self.loops.pop().unwrap();
        for c in ctx.continues {
            b.patch_jump(c, cont_target);
        }
        let end = b.current_pos();
        if let Some(jf) = jfalse {
            b.patch_jump(jf, end);
        }
        for br in ctx.breaks {
            b.patch_jump(br, end);
        }
        if per_iteration {
            self.emit_pop_scope(b);
        }
        self.redispatch_after_loop(b);
        Ok(())
    }

    fn compile_for_of(
        &mut self,
        b: &mut ChunkBuilder,
        declare: BindMode,
        target: &Expr,
        iter: &Expr,
        body: &Stmt,
    ) -> Result<(), String> {
        self.compile_expr(b, iter)?;
        let at = b.current_pos();
        b.emit(Op::CallBuiltin(ops::GETITER, 1), 0); // [iterator]
                                                     // A `for-of` over a non-iterable names the SOURCE expression:
                                                     // `for (const x of a)` reports `a is not iterable`, not the rendering
                                                     // of whatever `a` held. Same table the callee-naming uses.
                                                     //
                                                     // A CALL source gets V8's combined wording, since either half could be
                                                     // at fault: `for (const x of f())` is `f is not a function or its
                                                     // return value is not iterable`. Recording the whole subject rather
                                                     // than a marker keeps the runtime side one string substitution.
        match iter {
            Expr::Call { func, .. } => {
                let name = callee_text(func).unwrap_or_else(|| "(intermediate value)".into());
                self.call_sites
                    .push((at, format!("{name} is not a function or its return value")));
            }
            _ => self.note_call_site(at, iter),
        }
        self.iter_depth += 1;
        self.note_iter_depth(b);
        let r = self.loop_over(b, declare, target, body);
        self.iter_depth -= 1;
        self.note_iter_depth(b);
        r
    }

    fn compile_for_in(
        &mut self,
        b: &mut ChunkBuilder,
        declare: BindMode,
        target: &Expr,
        object: &Expr,
        body: &Stmt,
    ) -> Result<(), String> {
        // The object is kept in a temp for the whole loop: each key is re-checked
        // against it just before it is visited, because the body can delete one
        // (14.7.5.10 enumerates lazily, so a key deleted before its turn is never
        // visited). Without that, `for (const k in d) delete d.z` still visited
        // `z`.
        let obj_tmp = self.tmp_name("forin");
        self.compile_expr(b, object)?;
        self.name_const(b, &obj_tmp);
        b.emit(Op::Swap, 0);
        b.emit(Op::CallBuiltin(ops::DECLARE, 2), 0); // [obj]
        b.emit(Op::CallBuiltin(ops::FORIN_KEYS, 1), 0); // [keys_array]
        b.emit(Op::CallBuiltin(ops::GETITER, 1), 0); // [iterator]
        self.iter_depth += 1;
        self.note_iter_depth(b);
        let r = self.loop_over_inner(b, declare, target, body, Some(obj_tmp));
        self.iter_depth -= 1;
        self.note_iter_depth(b);
        r
    }

    /// `for await (target of iterable) body`. Obtains an async iterator, then each
    /// pass `await`s a `{value, done}` step (a native async iterator's promise, or
    /// the sync fallback's per-value await). The iterator lives in a temp local.
    fn compile_for_await(
        &mut self,
        b: &mut ChunkBuilder,
        declare: BindMode,
        target: &Expr,
        iter: &Expr,
        body: &Stmt,
    ) -> Result<(), String> {
        let iter_tmp = self.tmp_name("aiter");
        self.compile_expr(b, iter)?;
        let at = b.current_pos();
        b.emit(Op::CallBuiltin(ops::GET_ASYNC_ITER, 1), 0); // [iterator]
                                                            // `for await` over a non-iterable names the source AND says ASYNC:
                                                            // `for await (const x of o)` is `o is not async iterable`. Recording
                                                            // the whole subject keeps the runtime side one substitution, as the
                                                            // call-source wording above does.
        self.note_call_site(at, iter);
        self.name_const(b, &iter_tmp);
        b.emit(Op::Swap, 0);
        b.emit(Op::CallBuiltin(ops::DECLARE, 2), 0);
        b.emit(Op::Pop, 0);
        let start = b.current_pos();
        // step = await ASYNC_STEP(iterator)  -> {value, done}
        self.load_local(b, &iter_tmp);
        b.emit(Op::CallBuiltin(ops::ASYNC_STEP, 1), 0); // [stepPromise]
        b.emit(Op::CallBuiltin(ops::AWAIT, 1), 0); // [step]
        b.emit(Op::CallBuiltin(ops::ITER_RESULT, 1), 0); // [step]
        let step_tmp = self.tmp_name("astep");
        self.name_const(b, &step_tmp);
        b.emit(Op::Swap, 0);
        b.emit(Op::CallBuiltin(ops::DECLARE, 2), 0);
        b.emit(Op::Pop, 0);
        // if (step.done) break
        self.load_local(b, &step_tmp);
        self.name_const(b, "done");
        b.emit(Op::CallBuiltin(ops::GETATTR, 2), 0);
        b.emit(Op::CallBuiltin(ops::TRUTHY, 1), 0);
        let jdone = b.emit(Op::JumpIfTrue(0), 0);
        // target = step.value
        self.load_local(b, &step_tmp);
        self.name_const(b, "value");
        b.emit(Op::CallBuiltin(ops::GETATTR, 2), 0); // [value]
        let per_iteration = matches!(declare, BindMode::Lexical | BindMode::Const);
        if per_iteration {
            self.emit_push_scope(b);
        }
        self.bind_loop_target(b, target, declare)?;
        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
            break_depth: self.scope_depth,
            continue_depth: self.scope_depth,
            iter_depth: self.iter_depth,
            catches_continue: true,
            label: self.pending_label.take(),
        });
        self.compile_stmt(b, body)?;
        let cont_target = b.current_pos();
        if per_iteration {
            self.emit_pop_scope(b);
        }
        b.emit(Op::Jump(start), 0);
        let ctx = self.loops.pop().unwrap();
        for c in ctx.continues {
            b.patch_jump(c, cont_target);
        }
        // `done` arrives before the iteration scope is open; `break` from inside it
        // still has one to close.
        let break_target = b.current_pos();
        if per_iteration {
            b.emit(Op::CallBuiltin(ops::POP_SCOPE, 0), 0);
            b.emit(Op::Pop, 0);
        }
        // Leaving early closes the async iterator, running an async generator's
        // pending `finally` / calling a user iterator's `.return()`.
        self.load_local(b, &iter_tmp);
        b.emit(Op::CallBuiltin(ops::ITER_CLOSE, 1), 0);
        b.emit(Op::Pop, 0);
        let end = b.current_pos();
        b.patch_jump(jdone, end);
        for br in ctx.breaks {
            b.patch_jump(br, break_target);
        }
        self.redispatch_after_loop(b);
        Ok(())
    }

    /// Shared loop tail for for-of / for-in: iterator on TOS.
    fn loop_over(
        &mut self,
        b: &mut ChunkBuilder,
        declare: BindMode,
        target: &Expr,
        body: &Stmt,
    ) -> Result<(), String> {
        self.loop_over_inner(b, declare, target, body, None)
    }

    /// `alive_in` names the local holding a `for-in`'s object. When it is set,
    /// each key is re-checked against that object before it is bound, and a key
    /// the body already deleted is skipped rather than visited.
    fn loop_over_inner(
        &mut self,
        b: &mut ChunkBuilder,
        declare: BindMode,
        target: &Expr,
        body: &Stmt,
        alive_in: Option<String>,
    ) -> Result<(), String> {
        // `for (const v of …)` binds a FRESH `v` each pass, so a closure made in one
        // pass keeps that pass's element.
        let per_iteration = matches!(declare, BindMode::Lexical | BindMode::Const);
        let start = b.current_pos();
        b.emit(Op::CallBuiltin(ops::FORITER, 0), 0); // [iterator, value, has_next]
        let jdone = b.emit(Op::JumpIfFalse(0), 0); // pops has_next
        if let Some(obj_tmp) = &alive_in {
            b.emit(Op::Dup, 0); // [iterator, key, key]
            self.load_local(b, obj_tmp); // [iterator, key, key, obj]
            b.emit(Op::Swap, 0); // [iterator, key, obj, key]
            b.emit(Op::CallBuiltin(ops::FORIN_ALIVE, 2), 0); // [iterator, key, alive]
            let jalive = b.emit(Op::JumpIfTrue(0), 0);
            b.emit(Op::Pop, 0); // drop the dead key -> [iterator]
            b.emit(Op::Jump(start), 0);
            b.patch_jump(jalive, b.current_pos());
        }
        if per_iteration {
            self.emit_push_scope(b);
        }
        self.bind_loop_target(b, target, declare)?; // consumes value -> [iterator]
        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
            break_depth: self.scope_depth,
            continue_depth: self.scope_depth,
            iter_depth: self.iter_depth,
            catches_continue: true,
            label: self.pending_label.take(),
        });
        self.compile_stmt(b, body)?;
        let cont_target = b.current_pos();
        if per_iteration {
            self.emit_pop_scope(b);
        }
        b.emit(Op::Jump(start), 0);
        let ctx = self.loops.pop().unwrap();
        for c in ctx.continues {
            b.patch_jump(c, cont_target);
        }
        let done = b.current_pos();
        b.patch_jump(jdone, done);
        b.emit(Op::Pop, 0); // drop iterator
        let jafter = b.emit(Op::Jump(0), 0);
        let break_target = b.current_pos();
        // `break` out of a for-of closes the iterator (runs a generator's pending
        // `finally` / calls a user iterator's `.return()`), then drops it.
        if per_iteration {
            b.emit(Op::CallBuiltin(ops::POP_SCOPE, 0), 0);
            b.emit(Op::Pop, 0);
        }
        b.emit(Op::CallBuiltin(ops::ITER_CLOSE, 1), 0);
        b.emit(Op::Pop, 0); // ITER_CLOSE leaves its result; the `done` path popped
        let end = b.current_pos();
        b.patch_jump(jafter, end);
        for br in ctx.breaks {
            b.patch_jump(br, break_target);
        }
        // Every exit path above has already closed and dropped THIS loop's
        // iterator, so a signal re-dispatched here must not count it as live.
        self.iter_depth -= 1;
        self.redispatch_after_loop(b);
        self.iter_depth += 1;
        Ok(())
    }

    fn compile_switch(
        &mut self,
        b: &mut ChunkBuilder,
        disc: &Expr,
        cases: &[SwitchCase],
    ) -> Result<(), String> {
        let disc_tmp = self.tmp_name("switch");
        self.compile_expr(b, disc)?;
        self.name_const(b, &disc_tmp);
        b.emit(Op::Swap, 0);
        b.emit(Op::CallBuiltin(ops::DECLARE, 2), 0);
        b.emit(Op::Pop, 0);
        // All cases share ONE block scope, so `case 1: let x = …` is visible to the
        // later cases but dies with the switch. It opens BEFORE the test chain
        // because each case test jumps straight into its body.
        self.emit_push_scope(b);
        // …and every case's lexical names are hoisted into that one scope, so a
        // read from an EARLIER case is a dead-zone error rather than a lookup
        // that escapes to an outer binding.
        let all: Vec<Stmt> = cases.iter().flat_map(|c| c.body.iter().cloned()).collect();
        self.hoist_lexical(b, &all);
        // Emit the test chain: `if (disc === caseTest) goto bodyN`.
        let mut body_jumps: Vec<Option<usize>> = Vec::new();
        let mut default_idx: Option<usize> = None;
        for (i, case) in cases.iter().enumerate() {
            match &case.test {
                Some(t) => {
                    self.load_local(b, &disc_tmp);
                    self.compile_expr(b, t)?;
                    b.emit(Op::CallBuiltin(ops::STRICT_EQ, 2), 0);
                    let j = b.emit(Op::JumpIfTrue(0), 0);
                    body_jumps.push(Some(j));
                }
                None => {
                    default_idx = Some(i);
                    body_jumps.push(None);
                }
            }
        }
        // No test matched: jump to default (if any) or end.
        let no_match_jump = b.emit(Op::Jump(0), 0);
        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
            break_depth: self.scope_depth,
            continue_depth: self.scope_depth,
            iter_depth: self.iter_depth,
            catches_continue: false,
            label: None,
        });
        let mut body_starts: Vec<usize> = Vec::new();
        for case in cases {
            body_starts.push(b.current_pos());
            self.compile_stmts(b, &case.body)?;
        }
        let end = b.current_pos();
        // Patch each case test-jump to its body start.
        for (i, j) in body_jumps.iter().enumerate() {
            if let Some(j) = j {
                b.patch_jump(*j, body_starts[i]);
            }
        }
        match default_idx {
            Some(i) => b.patch_jump(no_match_jump, body_starts[i]),
            None => b.patch_jump(no_match_jump, end),
        }
        let ctx = self.loops.pop().unwrap();
        for br in ctx.breaks {
            b.patch_jump(br, end);
        }
        self.emit_pop_scope(b);
        self.redispatch_after_loop(b);
        Ok(())
    }

    fn compile_try(
        &mut self,
        b: &mut ChunkBuilder,
        block: &[Stmt],
        handler: &Option<(Option<Expr>, Vec<Stmt>)>,
        finalizer: &Option<Vec<Stmt>>,
    ) -> Result<(), String> {
        let block_chunk = self.compile_block_chunk(block)?;
        let handler_def = match handler {
            Some((param, body)) => match param {
                Some(Expr::Ident(n)) => {
                    let hbody = self.compile_block_chunk(body)?;
                    Some((Some(n.clone()), hbody))
                }
                // `catch ({ code })` / `catch ([a, b])`. The handler receives
                // ONE value under a name, so a pattern binds a temp and is
                // destructured out of it before the body runs. Only a bare
                // identifier was handled, so the pattern bound nothing at all
                // and the body saw a ReferenceError for every name in it.
                Some(pattern) => {
                    let tmp = self.tmp_name("catch");
                    let pattern = pattern.clone();
                    let name = tmp.clone();
                    let hbody = self.compile_chunk_with(body, move |s, cb| {
                        s.load_local(cb, &name);
                        s.destructure_src = Some(".catch".into());
                        let r = s.compile_bind(cb, &pattern, BindMode::Lexical);
                        s.destructure_src = None;
                        r
                    })?;
                    Some((Some(tmp), hbody))
                }
                None => {
                    let hbody = self.compile_block_chunk(body)?;
                    Some((None, hbody))
                }
            },
            None => None,
        };
        let final_chunk = match finalizer {
            Some(f) => {
                // 14.15.3: a `finally` that completes NORMALLY has its
                // completion DISCARDED — the try/catch value is what the
                // statement produces. `eval('try{5}finally{6}')` is 5, and was
                // 6 while the block updated the completion register like any
                // other.
                let saved = std::mem::take(&mut self.completion);
                let outer_slot = self.cslot();
                let saved_slot = std::mem::take(&mut self.completion_slot);
                let (saved_fin, body): (_, Vec<Stmt>) = if saved {
                    // The block tracks its own value in a register of its own,
                    // starting `undefined`.
                    let own = self.tmp_name("fin");
                    self.completion = true;
                    self.completion_slot = own.clone();
                    let mut body = vec![Stmt::from(StmtKind::Decl {
                        kind: DeclKind::Let,
                        decls: vec![Declarator {
                            target: Expr::Ident(own.clone()),
                            init: Some(Expr::Undefined),
                            bound: Vec::new(),
                        }],
                    })];
                    body.extend(f.iter().cloned());
                    (self.finalizer_completion.replace((own, outer_slot)), body)
                } else {
                    (self.finalizer_completion.take(), f.to_vec())
                };
                let chunk = self.compile_block_chunk(&body);
                self.finalizer_completion = saved_fin;
                self.completion = saved;
                self.completion_slot = saved_slot;
                Some(chunk?)
            }
            None => None,
        };
        let id = self.tries.len();
        self.tries.push(TryDef {
            block: block_chunk,
            handler: handler_def,
            finalizer: final_chunk,
        });
        b.emit(Op::LoadInt(id as i64), 0);
        b.emit(Op::CallBuiltin(ops::TRY, 1), 0);
        b.emit(Op::Pop, 0);
        // The try/catch/finally bodies ran as their own chunks, so a `return` or
        // a `break`/`continue` inside them left a signal instead of jumping.
        self.emit_signal_dispatch(b);
        Ok(())
    }

    /// Compile statements into a SEPARATE chunk (a try/catch/finally body). Loops
    /// opened outside it are unreachable by a plain jump, so `chunk_loop_base`
    /// moves up for the duration.
    fn compile_block_chunk(&mut self, stmts: &[Stmt]) -> Result<Chunk, String> {
        self.compile_chunk_with(stmts, |_, _| Ok(()))
    }

    /// A try/catch/finally body chunk, with `prelude` emitted ahead of the
    /// statements. Used to destructure a `catch ({ code })` parameter, which has
    /// to bind before the handler's first statement runs.
    fn compile_chunk_with(
        &mut self,
        stmts: &[Stmt],
        prelude: impl FnOnce(&mut Self, &mut ChunkBuilder) -> Result<(), String>,
    ) -> Result<Chunk, String> {
        let mut cb = ChunkBuilder::new();
        // A nested chunk runs on its OWN VM frame, so the enclosing chunk's
        // slots are not reachable from it — everything here goes by name. (The
        // slot analysis already refuses any chunk containing a `try`, which is
        // what builds these; this keeps that true if another one appears.)
        let saved_slot_table = std::mem::take(&mut self.slots);
        let base = std::mem::replace(&mut self.chunk_loop_base, self.loops.len());
        let signals = std::mem::take(&mut self.chunk_signals);
        let depth = std::mem::take(&mut self.scope_depth);
        let iters = std::mem::take(&mut self.iter_depth);
        let sites = std::mem::take(&mut self.call_sites);
        let yields = std::mem::take(&mut self.yield_sites);
        let marks = std::mem::take(&mut self.pos_marks);
        let events = std::mem::take(&mut self.iter_events);
        let r = (|| {
            prelude(self, &mut cb)?;
            self.hoist_lexical(&mut cb, stmts);
            self.hoist_funcs(&mut cb, stmts)?;
            self.compile_stmts(&mut cb, stmts)
        })();
        self.chunk_loop_base = base;
        self.scope_depth = depth;
        self.iter_depth = iters;
        self.slots = saved_slot_table;
        // A signal raised inside the nested chunk still has to be dispatched by a
        // loop in THIS chunk, so the flag propagates outward.
        self.chunk_signals |= signals;
        r?;
        let chunk = self.finish_chunk(cb);
        self.call_sites = sites;
        self.yield_sites = yields;
        self.pos_marks = marks;
        self.iter_events = events;
        Ok(chunk)
    }

    // ── functions ────────────────────────────────────────────────────────
    fn build_function(
        &mut self,
        name: &str,
        params: &[Param],
        body: &[Stmt],
        is_generator: bool,
        is_async: bool,
    ) -> Result<usize, String> {
        check_function_body(params, body)?;
        let (param_slots, prologue) = self.lower_params(params)?;
        let mut fb = ChunkBuilder::new();
        // Each function body is its own frame, so it gets its own slot table.
        // The analysis sees the parameter prologue (defaults, destructuring)
        // ahead of the body, which is the order they are emitted in.
        let mut planned: Vec<Stmt> = prologue.clone();
        planned.extend_from_slice(body);
        // A sloppy function with a simple parameter list gets a MAPPED
        // `arguments` object (10.4.4): the parameters and `arguments[i]` alias
        // each other. The aliasing lives in the parameter bindings, so those
        // must stay bindings — the chunk gets no frame slots — and a prologue op
        // links them. Only a body that can name `arguments` pays for any of it.
        let is_arrow = std::mem::take(&mut self.arrow_next);
        let simple_params = params
            .iter()
            .all(|p| !p.rest && p.default.is_none() && matches!(p.pattern, Expr::Ident(_)));
        let maps_arguments = !is_arrow
            && !params.is_empty()
            && simple_params
            && !(self.strict || has_use_strict(body))
            && crate::slots::mentions_arguments(&planned);
        let saved_slot_table = std::mem::replace(
            &mut self.slots,
            if self.debug || is_generator || is_async || maps_arguments || self.with_depth > 0 {
                Default::default()
            } else {
                crate::slots::plan(params, &planned, false)
            },
        );
        if maps_arguments {
            let names: Vec<String> = crate::slots::param_names(params);
            self.name_const(&mut fb, &names.join(","));
            fb.emit(Op::CallBuiltin(ops::MAP_ARGS, 1), 0);
            fb.emit(Op::Pop, 0);
        }
        // Prologue: a parameter arrives in the call environment (`bind_params`
        // ran before this chunk), so copy each slotted one into its slot once,
        // and everything after it is a bare `GetSlot`.
        for name in crate::slots::param_names(params) {
            if let Some(slot) = self.slot_of(&name) {
                self.name_const(&mut fb, &name);
                fb.emit(Op::CallBuiltin(ops::GETLOCAL, 1), 0);
                fb.emit(Op::SetSlot(slot), 0);
            }
        }
        // A function body is its own control-flow universe: `break`/`continue` can
        // never target a loop in the enclosing function.
        let saved_loops = std::mem::take(&mut self.loops);
        let saved_base = std::mem::replace(&mut self.chunk_loop_base, 0);
        let saved_signals = std::mem::take(&mut self.chunk_signals);
        let saved_depth = std::mem::take(&mut self.scope_depth);
        let saved_iters = std::mem::take(&mut self.iter_depth);
        let saved_agen = std::mem::replace(&mut self.in_async_generator, is_generator && is_async);
        // Strictness is inherited by every nested function and can only be
        // ADDED by a body's own directive prologue — never dropped.
        let saved_strict = self.strict;
        self.strict = self.strict || has_use_strict(body);
        // A nested function's statements are not the SCRIPT's, so none of them
        // may touch the completion register.
        let saved_completion = std::mem::take(&mut self.completion);
        let saved_finalizer = std::mem::take(&mut self.finalizer_completion);
        let saved_cslot = std::mem::take(&mut self.completion_slot);
        // Captured before the restore below, since the FuncDef is built after
        // `self.strict` has been put back to the enclosing value.
        let body_strict = self.strict;
        // The body is a chunk of its own, so its call sites are keyed to ITS
        // `op_hash`; the enclosing chunk's pending ones must not be swept in.
        let saved_sites = std::mem::take(&mut self.call_sites);
        let saved_marks = std::mem::take(&mut self.pos_marks);
        let saved_yields = std::mem::take(&mut self.yield_sites);
        let saved_events = std::mem::take(&mut self.iter_events);
        let r = (|| {
            // Function-body hoisting: `var` bindings first, so a same-named
            // function declaration below overwrites the `undefined` rather than
            // being overwritten by it. Parameters are already bound, and
            // `hoist_var_name` leaves an existing binding alone.
            self.hoist_vars(&mut fb, body)?;
            self.hoist_funcs(&mut fb, &prologue)?;
            self.hoist_lexical(&mut fb, body);
            self.hoist_funcs(&mut fb, body)?;
            self.compile_stmts(&mut fb, &prologue)?;
            self.compile_stmts(&mut fb, body)
        })();
        self.loops = saved_loops;
        self.chunk_loop_base = saved_base;
        self.chunk_signals = saved_signals;
        self.scope_depth = saved_depth;
        self.iter_depth = saved_iters;
        self.in_async_generator = saved_agen;
        self.strict = saved_strict;
        self.completion = saved_completion;
        self.finalizer_completion = saved_finalizer;
        self.completion_slot = saved_cslot;
        self.slots = saved_slot_table;
        r?;
        let def = FuncDef {
            name: name.to_string(),
            params: param_slots,
            chunk: self.finish_chunk(fb),
            is_arrow: false,
            is_generator,
            is_async,
            is_method: false,
            self_name: false,
            strict: body_strict,
            span: (0, 0),
            script: None,
        };
        self.call_sites = saved_sites;
        self.pos_marks = saved_marks;
        self.yield_sites = saved_yields;
        self.iter_events = saved_events;
        self.functions.push((name.to_string(), def));
        Ok(self.functions.len() - 1)
    }

    /// A FuncDef that only carries `span`: the source of a `class`, which has
    /// no function of its own when it declares no constructor.
    fn source_record(&mut self, name: &str, span: Span) -> usize {
        let def = FuncDef {
            name: name.to_string(),
            params: Vec::new(),
            chunk: ChunkBuilder::new().build(),
            is_arrow: false,
            is_generator: false,
            is_async: false,
            is_method: true,
            self_name: false,
            strict: true,
            span,
            script: None,
        };
        self.functions.push((name.to_string(), def));
        self.functions.len() - 1
    }

    fn build_arrow(
        &mut self,
        params: &[Param],
        body: &FnBody,
        is_async: bool,
    ) -> Result<usize, String> {
        let stmts = match body {
            FnBody::Block(b) => b.clone(),
            FnBody::Expr(e) => vec![Stmt::from(StmtKind::Return(Some((**e).clone())))],
        };
        self.arrow_next = true;
        let id = self.build_function("", params, &stmts, false, is_async)?;
        // Mark the template as an arrow so `this` is captured lexically.
        self.functions[id].1.is_arrow = true;
        Ok(id)
    }

    // ── classes ──────────────────────────────────────────────────────────
    /// Lower a `class` to runtime builder ops, leaving the class value on the
    /// stack: `MKCLASS` (name, parent, ctor) then `DEF_MEMBER`/`DEF_FIELD` for
    /// each member (each keeps the class on the stack).
    fn compile_class(&mut self, b: &mut ChunkBuilder, node: &ClassNode) -> Result<(), String> {
        // A class body is strict code unconditionally (10.2.4), directive or not.
        let saved_strict = std::mem::replace(&mut self.strict, true);
        let r = self.compile_class_body(b, node);
        self.strict = saved_strict;
        r
    }

    /// `#name` when this member is declared under a private name.
    fn private_key(m: &ClassMember) -> Option<&str> {
        match &m.key {
            Expr::Ident(s) if !m.computed && is_private(s) => Some(s),
            _ => None,
        }
    }

    /// Push the key of `.property` and name the ops that read and write through
    /// it: a name constant, or the private name the enclosing class bound under
    /// its own `#` spelling (see [`Self::declare_private_names`]).
    fn emit_property_name(&mut self, b: &mut ChunkBuilder, property: &str) -> (u16, u16) {
        if is_private(property) {
            self.load_local(b, property);
            (ops::PRIVATE_GET, ops::PRIVATE_SET)
        } else {
            self.name_const(b, property);
            (ops::GETATTR, ops::SETATTR)
        }
    }

    /// Bind each private name the class body declares in the scope just pushed.
    /// Resolving `#x` is then an ordinary scope lookup, which is what the
    /// PrivateEnvironment chain of 9.2 amounts to: an inner class shadows an
    /// outer one's name, closures keep the name of their own evaluation, and a
    /// direct `eval` sees it.
    fn declare_private_names(&mut self, b: &mut ChunkBuilder, node: &ClassNode) {
        let mut declared: Vec<&str> = Vec::new();
        for m in &node.members {
            let Some(name) = Self::private_key(m) else {
                continue;
            };
            // A getter and a setter declare one name between them.
            if declared.contains(&name) {
                continue;
            }
            declared.push(name);
            let brand = match (&m.kind, m.is_static) {
                (MemberKind::Field, _) => brand::FIELD,
                (_, false) => brand::METHOD,
                (_, true) => brand::STATIC_METHOD,
            };
            self.name_const(b, name);
            self.name_const(b, node.name.as_deref().unwrap_or_default());
            b.emit(Op::LoadInt(brand), 0);
            b.emit(Op::CallBuiltin(ops::PRIVATE_NAME, 3), 0);
            self.declare_as(b, &Expr::Ident(name.to_string()), BindMode::Const);
        }
    }

    fn compile_class_body(&mut self, b: &mut ChunkBuilder, node: &ClassNode) -> Result<(), String> {
        let cname = node.name.clone().unwrap_or_default();
        // 15.7.14 steps 8-17: the class body runs inside its OWN environment,
        // holding its private names and one immutable binding for the class
        // name, initialized to the class itself at step 17 — before the
        // static-field initializers of step 32. So `class C { static x = C.m();
        // static m(){return 5} }` is 5, and a class EXPRESSION's name
        // (`const K = class Inner { static s = Inner.name }`) is reachable from
        // inside the body even though it is never a binding outside it. The
        // constructor is created inside it too, so it closes over both.
        let body_scope =
            node.name.is_some() || node.members.iter().any(|m| Self::private_key(m).is_some());
        if body_scope {
            self.emit_push_scope(b);
            self.declare_private_names(b, node);
        }
        // Push name, parent (or undefined), constructor (or undefined).
        self.name_const(b, &cname);
        match &node.parent {
            Some(p) => {
                self.compile_expr(b, p)?;
                b.emit(Op::CallBuiltin(ops::CLASS_HERITAGE, 1), 0);
            }
            None => {
                b.emit(Op::LoadUndef, 0);
            }
        }
        let ctor = node
            .members
            .iter()
            .find(|m| m.kind == MemberKind::Constructor);
        match ctor {
            Some(m) => {
                let def_id = self.build_function(&cname, &m.params, &m.body, false, false)?;
                self.emit_mkfunc(b, def_id);
            }
            None => {
                b.emit(Op::LoadUndef, 0);
            }
        }
        // The class's source text (`String(C)`) rides on a FuncDef that is
        // never called, so its span is script-relative like any function's
        // and its id is rebased with the rest.
        let record = self.source_record(&cname, node.span);
        b.emit(Op::LoadInt(record as i64), 0);
        b.emit(Op::CallBuiltin(ops::MKCLASS, 4), 0); // -> [class]

        if let Some(name) = &node.name {
            b.emit(Op::Dup, 0); // [class, class]
            self.declare_as(b, &Expr::Ident(name.clone()), BindMode::Const); // [class]
        }

        // `ClassDefinitionEvaluation` (15.7.14) installs every method and
        // accessor while evaluating the class body, and only then runs the
        // static-field initializers (step 32). So a static field may call a
        // static method declared after it, and `getOwnPropertyNames(C)` lists
        // the methods before the fields regardless of source order.
        // A `static { … }` block is a static ELEMENT, not a method: it belongs in
        // the deferred group with the field initializers and runs interleaved
        // with them in source order (both filters are stable over `members`).
        let deferred = |k: &MemberKind| matches!(k, MemberKind::Field | MemberKind::StaticBlock);
        // Computed keys are evaluated in SOURCE order across every element
        // (15.7.14 ClassElementEvaluation runs top to bottom), although the
        // fields they name are installed later. So a field's computed key is
        // evaluated and parked in a hidden binding during the first pass, at
        // its position among the methods, and read back by the second.
        let mut events: Vec<(usize, bool)> = Vec::new();
        for (i, m) in node.members.iter().enumerate() {
            if !deferred(&m.kind) {
                events.push((i, false));
            } else if m.computed && m.kind == MemberKind::Field {
                events.push((i, true));
            }
        }
        for (i, m) in node.members.iter().enumerate() {
            if deferred(&m.kind) {
                events.push((i, false));
            }
        }
        let mut stash: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
        let mut static_block_n = 0usize;
        for (idx, park_key) in events {
            let m = &node.members[idx];
            if park_key {
                let tmp = self.tmp_name("ckey");
                self.compile_expr(b, &m.key)?;
                b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0);
                self.declare_as(b, &Expr::Ident(tmp.clone()), BindMode::Lexical);
                stash.insert(idx, tmp);
                continue;
            }
            match m.kind {
                MemberKind::Constructor => {}
                MemberKind::Field if m.is_static => {
                    // A static field is evaluated once at class-definition time and
                    // defined (7.3.7 DefineField, not assigned) on the constructor,
                    // so it replaces the class's own `name` or `length` and never
                    // runs an inherited setter.
                    let slot = self.emit_static_initializer(b, m.field_init.as_ref());
                    b.emit(Op::Dup, 0); // [class, class]
                    self.emit_field_key(b, m, stash.get(&idx))?; // [class, class, name]
                    b.emit(Op::Swap, 0); // [class, name, class]
                    self.name_const(b, &slot);
                    b.emit(Op::CallBuiltin(ops::CALL_METHOD, 2), 0); // [class, name, val]
                                                                     // 15.7.10: a static field's initializer is named after the
                                                                     // field (`static s = function(){}` → `s`).
                    if let Some(e) = m.field_init.as_ref().filter(|e| Self::is_anon_fn_def(e)) {
                        match (&m.key, m.computed) {
                            (Expr::Str(s) | Expr::Ident(s), false) => self.infer_name(b, e, s),
                            _ => {
                                // [.., name, val] -> [.., name, fn] via NAMED_EVAL.
                                b.emit(Op::Swap, 0); // [.., val, name]
                                b.emit(Op::Dup, 0); // [.., val, name, name]
                                b.emit(Op::Rot, 0); // [.., name, name, val]
                                b.emit(Op::LoadInt(member::METHOD), 0);
                                b.emit(Op::Swap, 0); // [.., name, name, kind, val]
                                b.emit(Op::CallBuiltin(ops::NAMED_EVAL, 3), 0);
                            }
                        }
                    }
                    b.emit(Op::LoadInt(member::STATIC_FIELD), 0);
                    b.emit(Op::Swap, 0); // [class, name, kind, val]
                    b.emit(Op::LoadTrue, 0); // is_static
                    b.emit(Op::Swap, 0); // [class, name, kind, static, val]
                    b.emit(Op::CallBuiltin(ops::DEF_MEMBER, 5), 0); // -> [class]
                    self.emit_drop_slot(b, &slot);
                }
                MemberKind::Field => {
                    // [class] name thunk name_anon -> DEF_FIELD -> [class]
                    self.emit_field_key(b, m, stash.get(&idx))?;
                    let init = m.field_init.clone().unwrap_or(Expr::Undefined);
                    // 15.7.10: `class C { f = function(){} }` names the function
                    // `f`. An instance field's initializer runs per-instance from
                    // a thunk, and under a computed key the key is only known at
                    // class-definition time, so the decision travels to the host
                    // as a flag rather than as an emitted rename.
                    let name_anon = Self::is_anon_fn_def(&init);
                    let stmts = vec![Stmt::from(StmtKind::Return(Some(init)))];
                    let def_id = self.build_function("", &[], &stmts, false, false)?;
                    self.emit_mkfunc(b, def_id);
                    b.emit(
                        if name_anon {
                            Op::LoadTrue
                        } else {
                            Op::LoadFalse
                        },
                        0,
                    );
                    b.emit(Op::CallBuiltin(ops::DEF_FIELD, 4), 0);
                }
                MemberKind::StaticBlock => {
                    // `static { … }` runs ONCE at class-definition time with
                    // `this` bound to the constructor — exactly what a static
                    // method called as `C.m()` gets. So it is compiled as a
                    // static method under a HIDDEN key, invoked, and removed
                    // again; the `@@` prefix keeps it out of every enumeration
                    // (`Object.getOwnPropertyNames(C)` and friends filter
                    // internal slots) for the window in which it exists, and the
                    // counter keeps sibling blocks from colliding.
                    static_block_n += 1;
                    let slot = format!("@@staticBlock:{static_block_n}");
                    // [class] name kind static fn -> DEF_MEMBER -> [class]
                    self.name_const(b, &slot);
                    b.emit(Op::LoadInt(member::METHOD), 0);
                    b.emit(Op::LoadTrue, 0);
                    let def_id = self.build_function("", &[], &m.body, false, false)?;
                    self.functions[def_id].1.is_method = true;
                    self.emit_mkfunc(b, def_id);
                    b.emit(Op::CallBuiltin(ops::DEF_MEMBER, 5), 0);
                    // [class] -> C[slot]() -> discard the result
                    b.emit(Op::Dup, 0);
                    self.name_const(b, &slot);
                    b.emit(Op::CallBuiltin(ops::CALL_METHOD, 2), 0);
                    b.emit(Op::Pop, 0);
                    // [class] -> delete C[slot] -> discard the Bool
                    b.emit(Op::Dup, 0);
                    self.name_const(b, &slot);
                    self.emit_bool(b, false);
                    b.emit(Op::CallBuiltin(ops::DELPROP_NAME, 3), 0);
                    b.emit(Op::Pop, 0);
                }
                MemberKind::Method | MemberKind::Get | MemberKind::Set => {
                    // [class] name kind static fn -> DEF_MEMBER -> [class]
                    self.emit_member_key(b, m)?;
                    let kind = match m.kind {
                        MemberKind::Get => member::GET,
                        MemberKind::Set => member::SET,
                        _ => member::METHOD,
                    };
                    let static_op = if m.is_static {
                        Op::LoadTrue
                    } else {
                        Op::LoadFalse
                    };
                    // A COMPUTED key is only known at run time, so the method is
                    // named there (SetFunctionName via `NAMED_EVAL`): a symbol
                    // key gives `[description]`, so `class C { [Symbol.iterator]()
                    // {} }` is named `[Symbol.iterator]`, not `''`.
                    // [class, key] Dup kind fn -> NAMED_EVAL -> [class, key, fn]
                    // kind static -> [class, key, fn, kind, static]
                    // Rot -> [class, key, kind, static, fn]
                    if m.computed {
                        let def_id = self.build_function(
                            "",
                            &m.params,
                            &m.body,
                            m.is_generator,
                            m.is_async,
                        )?;
                        self.functions[def_id].1.is_method = true;
                        self.functions[def_id].1.span = m.span;
                        b.emit(Op::Dup, 0);
                        b.emit(Op::LoadInt(kind), 0);
                        self.emit_mkfunc(b, def_id);
                        b.emit(Op::CallBuiltin(ops::NAMED_EVAL, 3), 0);
                        b.emit(Op::LoadInt(kind), 0);
                        b.emit(static_op, 0);
                        b.emit(Op::Rot, 0);
                        b.emit(Op::CallBuiltin(ops::DEF_MEMBER, 5), 0);
                        continue;
                    }
                    b.emit(Op::LoadInt(kind), 0);
                    b.emit(static_op, 0);
                    // 10.2.9 step 4: an accessor's function name carries the
                    // `get `/`set ` prefix — `class C { get gg(){} }` gives
                    // `get gg`, not `gg`.
                    let mname = match &m.key {
                        Expr::Str(s) | Expr::Ident(s) if !m.computed => match m.kind {
                            MemberKind::Get => format!("get {s}"),
                            MemberKind::Set => format!("set {s}"),
                            _ => s.clone(),
                        },
                        _ => String::new(),
                    };
                    let def_id = self.build_function(
                        &mname,
                        &m.params,
                        &m.body,
                        m.is_generator,
                        m.is_async,
                    )?;
                    // A class method/accessor is a MethodDefinition: not a
                    // constructor, so it owns no `prototype` property.
                    self.functions[def_id].1.is_method = true;
                    self.functions[def_id].1.span = m.span;
                    self.emit_mkfunc(b, def_id);
                    b.emit(Op::CallBuiltin(ops::DEF_MEMBER, 5), 0);
                }
            }
        }
        if body_scope {
            self.emit_pop_scope(b);
        }
        Ok(())
    }

    /// Install a hidden static method whose body is `return <init>` and leave
    /// `[class]` as it was; the name of its slot is returned. A static field's
    /// initializer is called through it so that `this` is the class and `super`
    /// property accesses see the class's home object, as for a static method.
    fn emit_static_initializer(&mut self, b: &mut ChunkBuilder, init: Option<&Expr>) -> String {
        self.static_init_n += 1;
        let slot = format!("@@staticInit:{}", self.static_init_n);
        self.name_const(b, &slot);
        b.emit(Op::LoadInt(member::METHOD), 0);
        b.emit(Op::LoadTrue, 0);
        let body = vec![Stmt::from(StmtKind::Return(Some(
            init.cloned().unwrap_or(Expr::Undefined),
        )))];
        let def_id = self
            .build_function("", &[], &body, false, false)
            .expect("a `return <expr>` body always compiles if the initializer did");
        self.functions[def_id].1.is_method = true;
        self.emit_mkfunc(b, def_id);
        b.emit(Op::CallBuiltin(ops::DEF_MEMBER, 5), 0);
        slot
    }

    /// Remove the hidden slot [`Self::emit_static_initializer`] created.
    fn emit_drop_slot(&mut self, b: &mut ChunkBuilder, slot: &str) {
        b.emit(Op::Dup, 0);
        self.name_const(b, slot);
        self.emit_bool(b, false);
        b.emit(Op::CallBuiltin(ops::DELPROP_NAME, 3), 0);
        b.emit(Op::Pop, 0);
    }

    /// A field's key: the parked value of a computed one, else
    /// [`Self::emit_member_key`].
    fn emit_field_key(
        &mut self,
        b: &mut ChunkBuilder,
        m: &ClassMember,
        parked: Option<&String>,
    ) -> Result<(), String> {
        match parked {
            Some(tmp) => {
                self.load_local(b, tmp);
                Ok(())
            }
            None => self.emit_member_key(b, m),
        }
    }

    /// `IsAnonymousFunctionDefinition(expr)` — the SYNTACTIC predicate that
    /// decides whether NamedEvaluation applies. It is deliberately not a runtime
    /// "does this function have an empty name" test: measured against node
    /// v26.7.0, `const anon = (0, function(){}); ({ m: anon }).m.name` is `""`,
    /// because the property definition's right-hand side is an
    /// IdentifierReference, not a function definition. Renaming by value would
    /// also mutate a function the program still holds under another binding.
    fn is_anon_fn_def(init: &Expr) -> bool {
        match init {
            Expr::Function { name: None, .. } => true,
            Expr::Class(node) => node.name.is_none(),
            _ => false,
        }
    }

    /// If `init` is an anonymous function/arrow/class (value already on TOS), set
    /// its `.name` to `name` (JS binding name-inference). No-op otherwise.
    fn infer_name(&mut self, b: &mut ChunkBuilder, init: &Expr, name: &str) {
        if !Self::is_anon_fn_def(init) {
            return;
        }
        // [fn] Dup; .name = name; drop the SETATTR result.
        b.emit(Op::Dup, 0);
        self.name_const(b, "name");
        self.strlit(b, name);
        b.emit(Op::CallBuiltin(ops::SETATTR, 3), 0);
        b.emit(Op::Pop, 0);
    }

    /// Compile a member's VALUE with the key already on the stack, applying
    /// NamedEvaluation (10.2.9 SetFunctionName) when the value is an anonymous
    /// function definition — `{ m: function(){} }`, `{ m(){} }`, `{ [k]: () => {} }`,
    /// `class C { static [k] = function(){} }`.
    ///
    /// A literal key resolves at compile time; a computed one is only known at
    /// run time, so the key already on the stack is duplicated and handed to
    /// `NAMED_EVAL` along with `kind` (which supplies the `get `/`set ` prefix).
    /// Leaves exactly one value on the stack either way, so every caller's
    /// arity is unchanged.
    fn emit_keyed_value(
        &mut self,
        b: &mut ChunkBuilder,
        key: &Expr,
        value: &Expr,
        computed: bool,
        kind: i64,
    ) -> Result<(), String> {
        match (Self::is_anon_fn_def(value), computed, key) {
            (true, false, Expr::Str(s)) => {
                self.compile_expr(b, value)?;
                let name = match kind {
                    member::GET => format!("get {s}"),
                    member::SET => format!("set {s}"),
                    _ => s.clone(),
                };
                self.infer_name(b, value, &name);
            }
            // [.., key] -> [.., key, key, kind, fn] -> NAMED_EVAL -> [.., key, fn]
            (true, true, _) => {
                b.emit(Op::Dup, 0);
                b.emit(Op::LoadInt(kind), 0);
                self.compile_expr(b, value)?;
                b.emit(Op::CallBuiltin(ops::NAMED_EVAL, 3), 0);
            }
            _ => self.compile_expr(b, value)?,
        }
        Ok(())
    }

    /// Push a class/object member's property key: a computed expression coerced
    /// via `PROPKEY` (Symbol-aware), or a static name constant.
    fn emit_member_key(&mut self, b: &mut ChunkBuilder, m: &ClassMember) -> Result<(), String> {
        if m.computed {
            self.compile_expr(b, &m.key)?;
            b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0);
        } else if let Expr::Str(s) = &m.key {
            self.name_const(b, s);
        } else {
            // A private name: the identity `#x` is bound to.
            self.compile_expr(b, &m.key)?;
        }
        Ok(())
    }

    // ── generators / yield ───────────────────────────────────────────────
    fn compile_yield(
        &mut self,
        b: &mut ChunkBuilder,
        arg: &Option<Box<Expr>>,
        delegate: bool,
    ) -> Result<(), String> {
        if delegate && self.in_async_generator {
            // `yield* x` inside an `async function*` delegates over the ASYNC
            // iterator: await each step, re-yield its value, and evaluate to the
            // delegate's return value.
            match arg {
                Some(e) => self.compile_expr(b, e)?,
                None => {
                    b.emit(Op::LoadUndef, 0);
                }
            }
            b.emit(Op::CallBuiltin(ops::GET_ASYNC_ITER, 1), 0); // [aiter]
            let start = b.current_pos();
            b.emit(Op::Dup, 0); // [aiter, aiter]
            b.emit(Op::CallBuiltin(ops::ASYNC_STEP, 1), 0); // [aiter, stepPromise]
            b.emit(Op::CallBuiltin(ops::AWAIT, 1), 0); // [aiter, step]
            b.emit(Op::CallBuiltin(ops::ITER_RESULT, 1), 0); // [aiter, step]
            b.emit(Op::Dup, 0); // [aiter, step, step]
            self.name_const(b, "done");
            b.emit(Op::CallBuiltin(ops::GETATTR, 2), 0);
            b.emit(Op::CallBuiltin(ops::TRUTHY, 1), 0);
            let jdone = b.emit(Op::JumpIfTrue(0), 0); // [aiter, step]
            self.name_const(b, "value");
            b.emit(Op::CallBuiltin(ops::GETATTR, 2), 0); // [aiter, value]
            let at = b.emit(Op::CallBuiltin(ops::YIELD, 1), 0); // [aiter, sent]
            self.yield_sites.push((at, self.iter_depth));
            b.emit(Op::Pop, 0); // [aiter]
            b.emit(Op::Jump(start), 0);
            let done = b.current_pos();
            b.patch_jump(jdone, done);
            self.name_const(b, "value"); // [aiter, step, "value"]
            b.emit(Op::CallBuiltin(ops::GETATTR, 2), 0); // [aiter, returnValue]
            b.emit(Op::Swap, 0); // [returnValue, aiter]
            b.emit(Op::Pop, 0); // [returnValue]
        } else if delegate {
            // `yield* iterable`: step the delegate through the iterator protocol,
            // re-yielding each value and FORWARDING whatever `.next(x)` sent in.
            // The expression's value is the delegate's RETURN value, which
            // `FORITER` discards — hence the explicit `.next()` calls.
            let sent_tmp = self.tmp_name("delegated");
            match arg {
                Some(e) => self.compile_expr(b, e)?,
                None => {
                    b.emit(Op::LoadUndef, 0);
                }
            }
            b.emit(Op::CallBuiltin(ops::GETITER, 1), 0); // [iterator]
                                                         // The delegate is parked on the stack for the whole delegation, so
                                                         // it counts as a live iterator: a `.return()`/`.throw()` injected
                                                         // into the OUTER generator has to close it (7.4.9 IteratorClose),
                                                         // which is what runs the delegate's pending `finally`.
            self.iter_depth += 1;
            self.note_iter_depth(b);
            self.name_const(b, &sent_tmp);
            b.emit(Op::LoadUndef, 0);
            b.emit(Op::CallBuiltin(ops::DECLARE, 2), 0);
            b.emit(Op::Pop, 0);
            let start = b.current_pos();
            // One delegation step: `next(sent)`, or — after a forced
            // `.return()`/`.throw()` — the delegate's `return`/`throw`.
            self.load_local(b, &sent_tmp);
            b.emit(Op::CallBuiltin(ops::DELEGATE_STEP, 1), 0); // [iterator, step]
            b.emit(Op::Dup, 0);
            self.name_const(b, "done");
            b.emit(Op::CallBuiltin(ops::GETATTR, 2), 0);
            b.emit(Op::CallBuiltin(ops::TRUTHY, 1), 0);
            let jdone = b.emit(Op::JumpIfTrue(0), 0); // [iterator, step]
            self.name_const(b, "value");
            b.emit(Op::CallBuiltin(ops::GETATTR, 2), 0); // [iterator, value]
            let at = b.emit(Op::CallBuiltin(ops::YIELD_DELEGATE, 1), 0); // [iterator, sent]
            self.yield_sites.push((at, self.iter_depth));
            self.name_const(b, &sent_tmp);
            b.emit(Op::Swap, 0);
            b.emit(Op::CallBuiltin(ops::SETLOCAL, 2), 0);
            b.emit(Op::Pop, 0);
            b.emit(Op::Jump(start), 0);
            let done = b.current_pos();
            b.patch_jump(jdone, done);
            self.name_const(b, "value"); // [iterator, step, "value"]
            b.emit(Op::CallBuiltin(ops::GETATTR, 2), 0); // [iterator, returnValue]
            b.emit(Op::Swap, 0);
            b.emit(Op::Pop, 0); // [returnValue]
            self.iter_depth -= 1;
            self.note_iter_depth(b);
        } else {
            match arg {
                Some(e) => self.compile_expr(b, e)?,
                None => {
                    b.emit(Op::LoadUndef, 0);
                }
            }
            // YIELD suspends and leaves the value sent by `.next(x)` on the stack.
            let at = b.emit(Op::CallBuiltin(ops::YIELD, 1), 0);
            self.yield_sites.push((at, self.iter_depth));
        }
        Ok(())
    }

    /// Lower a formal-parameter list into simple slots plus prologue statements
    /// (defaults + destructuring), executed at the top of the body.
    fn lower_params(&mut self, params: &[Param]) -> Result<(Vec<ParamSlot>, Vec<Stmt>), String> {
        // Strict code refuses a DUPLICATE parameter name, and refuses `eval` or
        // `arguments` as one. Both are early errors, so they fire before the
        // body runs — sloppy code still allows the duplicate, where the LAST
        // one wins.
        if self.strict {
            let mut seen: Vec<String> = Vec::new();
            for p in params {
                for n in binding_names(&p.pattern) {
                    if RESERVED_IN_STRICT.contains(&n.as_str()) {
                        return Err(strict_reserved_error());
                    }
                    if seen.contains(&n) {
                        return Err(
                            "SyntaxError: Duplicate parameter name not allowed in this context"
                                .to_string(),
                        );
                    }
                    seen.push(n);
                }
            }
        }
        let mut slots = Vec::new();
        let mut prologue: Vec<Stmt> = Vec::new();
        for (i, p) in params.iter().enumerate() {
            if p.rest {
                let name = match &p.pattern {
                    Expr::Ident(n) => n.clone(),
                    _ => return Err("SyntaxError: rest parameter must be an identifier".into()),
                };
                slots.push(ParamSlot {
                    name,
                    rest: true,
                    has_default: false,
                });
                continue;
            }
            match &p.pattern {
                Expr::Ident(name) => {
                    slots.push(ParamSlot {
                        name: name.clone(),
                        rest: false,
                        has_default: p.default.is_some(),
                    });
                    if let Some(d) = &p.default {
                        prologue.push(default_stmt(name, d));
                    }
                }
                pattern => {
                    let slot = match &p.default {
                        Some(_) => DEFAULTED_PARAM_SLOT,
                        None => PARAM_SLOT,
                    };
                    let synth = format!("{slot}{i}");
                    slots.push(ParamSlot {
                        name: synth.clone(),
                        rest: false,
                        has_default: p.default.is_some(),
                    });
                    if let Some(d) = &p.default {
                        prologue.push(default_stmt(&synth, d));
                    }
                    prologue.push(Stmt::from(StmtKind::Decl {
                        kind: DeclKind::Let,
                        decls: vec![Declarator {
                            target: pattern.clone(),
                            init: Some(Expr::Ident(synth)),
                            bound: Vec::new(),
                        }],
                    }));
                }
            }
        }
        Ok((slots, prologue))
    }

    // ── expressions ──────────────────────────────────────────────────────
    fn compile_expr(&mut self, b: &mut ChunkBuilder, e: &Expr) -> Result<(), String> {
        match e {
            Expr::Undefined => {
                b.emit(Op::LoadUndef, 0);
            }
            // A hole only carries its extra meaning INSIDE an array literal
            // (`compile_array` records it); evaluated anywhere else it is just
            // the `undefined` an elided read produces.
            Expr::Hole => {
                b.emit(Op::LoadUndef, 0);
            }
            Expr::Null => {
                b.emit(Op::CallBuiltin(ops::LOAD_NULL, 0), 0);
            }
            Expr::True => {
                b.emit(Op::LoadTrue, 0);
            }
            Expr::False => {
                b.emit(Op::LoadFalse, 0);
            }
            Expr::Number(n) => {
                b.emit(Op::LoadFloat(*n), 0);
            }
            Expr::BigInt(digits) => {
                // The canonical decimal digit string travels as a native constant;
                // MKBIGINT parses it into a heap BigInt at runtime.
                let k = b.add_constant(Value::str(digits));
                b.emit(Op::LoadConst(k), 0);
                b.emit(Op::CallBuiltin(ops::MKBIGINT, 1), 0);
            }
            Expr::Regex(pat, flags) => {
                let kp = b.add_constant(Value::str(pat));
                b.emit(Op::LoadConst(kp), 0);
                let kf = b.add_constant(Value::str(flags));
                b.emit(Op::LoadConst(kf), 0);
                b.emit(Op::CallBuiltin(ops::MKREGEX, 2), 0);
            }
            Expr::Str(s) => self.strlit(b, s),
            Expr::Template { quasis, exprs } => self.compile_template(b, quasis, exprs)?,
            Expr::TaggedTemplate {
                tag,
                quasis,
                raws,
                exprs,
            } => self.compile_tagged_template(b, tag, quasis, raws, exprs)?,
            Expr::Ident(n) => self.load_local(b, n),
            Expr::This => {
                b.emit(Op::CallBuiltin(ops::THIS, 0), 0);
            }
            Expr::Array(items) => self.compile_array(b, items)?,
            Expr::Object(props) => self.compile_object(b, props)?,
            Expr::Spread(inner) => self.compile_expr(b, inner)?,
            Expr::Logical(op, l, r) => self.compile_logical(b, *op, l, r)?,
            Expr::Unary(op, e) => self.compile_unary(b, *op, e)?,
            Expr::Binary(op, l, r) => self.compile_binary(b, *op, l, r)?,
            Expr::Conditional { test, cons, alt } => {
                self.compile_condition(b, test)?;
                let jf = b.emit(Op::JumpIfFalse(0), 0);
                self.compile_expr(b, cons)?;
                let je = b.emit(Op::Jump(0), 0);
                let els = b.current_pos();
                b.patch_jump(jf, els);
                self.compile_expr(b, alt)?;
                let end = b.current_pos();
                b.patch_jump(je, end);
            }
            // A COMPOUND assignment (`o[k()] += 1`) evaluates the target
            // reference once. Handled ahead of the plain-`=` arms below because
            // it must keep that reference on the stack across the read, the
            // computation and the write, which a plain assignment never does.
            // An unassignable target is rejected (or, for a call, deferred to a
            // runtime ReferenceError) before anything else looks at it. A
            // destructuring pattern is only legal for plain `=`.
            Expr::Assign { target, op, .. }
                if self.reject_bad_target(
                    b,
                    target,
                    op.is_none(),
                    "Invalid left-hand side in assignment",
                )? =>
            {
                // The throw is already emitted; leave a value for the
                // expression's consumer (never reached).
                b.emit(Op::LoadUndef, 0);
            }
            Expr::Update { target, prefix, .. }
                if self.reject_bad_target(
                    b,
                    target,
                    false,
                    if *prefix {
                        "Invalid left-hand side expression in prefix operation"
                    } else {
                        "Invalid left-hand side expression in postfix operation"
                    },
                )? =>
            {
                b.emit(Op::LoadUndef, 0);
            }
            Expr::Assign {
                target,
                op: Some(aop),
                value,
            } => self.compile_compound_assign(b, target, *aop, value)?,
            // 13.15.1 / 13.4.1: strict code may not assign to, or update,
            // `eval` or `arguments`. Both are early errors.
            Expr::Assign { target, .. } | Expr::Update { target, .. }
                if self.strict
                    && matches!(&**target, Expr::Ident(n)
                        if RESERVED_IN_STRICT.contains(&n.as_str())) =>
            {
                return Err(strict_reserved_error());
            }
            Expr::Assign { target, value, .. } => match &**target {
                // 13.15.2 steps 1.a-1.f: for a PROPERTY target the reference is
                // evaluated first — the object, then the key — and only then the
                // right-hand side. Routing these through `compile_bind` emitted
                // the value first and the reference after, so every side effect
                // in the target ran in the wrong order: `o[k()] = v()` called
                // `v` before `k`, and `a[i++] = f()` passed `f` the
                // already-incremented index. Both builtins return the value they
                // stored, which is also the value of the assignment expression,
                // so the `Dup`/`Rot`/`Pop` the generic path needed all fall away.
                Expr::Member {
                    object, property, ..
                } if matches!(**object, Expr::Super) => {
                    self.name_const(b, property); // [name]
                    self.compile_expr(b, value)?; // [name, value]
                    b.emit(Op::CallBuiltin(ops::SUPER_SET, 2), 0); // [value]
                }
                Expr::Index { object, index, .. } if matches!(**object, Expr::Super) => {
                    self.compile_expr(b, index)?; // [key]
                    b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0);
                    self.compile_expr(b, value)?; // [key, value]
                    b.emit(Op::CallBuiltin(ops::SUPER_SET, 2), 0); // [value]
                }
                Expr::Member {
                    object, property, ..
                } => {
                    self.compile_expr(b, object)?; // [recv]
                    let (_, set) = self.emit_property_name(b, property); // [recv, name]
                    self.compile_expr(b, value)?; // [recv, name, value]
                    b.emit(Op::CallBuiltin(set, 3), 0); // [value]
                }
                Expr::Index { object, index, .. } => {
                    self.compile_expr(b, object)?; // [recv]
                    self.compile_expr(b, index)?; // [recv, idx]
                    self.compile_expr(b, value)?; // [recv, idx, value]
                    b.emit(Op::CallBuiltin(ops::SETITEM, 3), 0); // [value]
                }
                _ => {
                    self.compile_expr(b, value)?;
                    // 13.15.2 step 1.e: `h = function(){}` names the function `h`.
                    // Only an IdentifierReference target counts — `o.p = function(){}`
                    // leaves the name empty in node too.
                    if let Expr::Ident(n) = &**target {
                        self.infer_name(b, value, n);
                    }
                    b.emit(Op::Dup, 0); // assignment yields the value
                    self.destructure_src = destructure_source_text(value);
                    let r = self.compile_bind(b, target, BindMode::Assign);
                    self.destructure_src = None;
                    r?;
                }
            },
            Expr::Update { op, prefix, target } => self.compile_update(b, *op, *prefix, target)?,
            // A chain's ROOT opens the frame its `?.` links park their jumps
            // in; nested links see it already open and add to it.
            Expr::Call { pos, .. } | Expr::Member { pos, .. } | Expr::Index { pos, .. }
                if self.opt_chain.is_empty() && Self::spine_has_optional(e) =>
            {
                let start = b.current_pos();
                self.compile_chain_root(b, e)?;
                self.mark_pos(b, start, *pos, PosScope::Operation);
            }
            Expr::Call {
                func,
                args,
                optional,
                pos,
            } => {
                let start = b.current_pos();
                self.compile_call(b, func, args, *optional)?;
                self.mark_pos(b, start, *pos, PosScope::Operation);
            }
            Expr::New { callee, args, pos } => {
                let start = b.current_pos();
                self.compile_new(b, callee, args)?;
                self.mark_pos(b, start, *pos, PosScope::Operation);
            }
            Expr::Member {
                object,
                property,
                optional,
                pos,
            } => {
                let start = b.current_pos();
                self.compile_member(b, object, property, *optional)?;
                self.mark_pos(b, start, *pos, PosScope::Operation);
            }
            Expr::Index {
                object,
                index,
                optional,
                pos,
            } => {
                let start = b.current_pos();
                self.compile_index(b, object, index, *optional)?;
                self.mark_pos(b, start, *pos, PosScope::Operation);
            }
            Expr::Function {
                params,
                body,
                is_arrow,
                name,
                is_generator,
                is_async,
                is_method,
                span,
            } => {
                let def_id = if *is_arrow {
                    self.build_arrow(params, body, *is_async)?
                } else {
                    let n = name.clone().unwrap_or_default();
                    let stmts = match body {
                        FnBody::Block(b) => b.clone(),
                        FnBody::Expr(e) => vec![Stmt::from(StmtKind::Return(Some((**e).clone())))],
                    };
                    let id = self.build_function(&n, params, &stmts, *is_generator, *is_async)?;
                    // A NAMED function expression binds its own name inside the body
                    // (object/class methods parse with `name: None`, so this only
                    // fires for `function name(…) {…}` in expression position).
                    if name.is_some() {
                        self.functions[id].1.self_name = true;
                    }
                    self.functions[id].1.is_method = *is_method;
                    id
                };
                self.functions[def_id].1.span = *span;
                self.emit_mkfunc(b, def_id);
            }
            Expr::Class(node) => self.compile_class(b, node)?,
            Expr::Super => {
                // Bare `super` only appears as a call/member callee, handled by
                // compile_call / compile_member; a stray `super` yields undefined.
                b.emit(Op::LoadUndef, 0);
            }
            Expr::NewTarget => {
                b.emit(Op::CallBuiltin(ops::NEW_TARGET, 0), 0);
            }
            Expr::Yield { arg, delegate } => self.compile_yield(b, arg, *delegate)?,
            Expr::Await(inner, pos) => {
                self.compile_expr(b, inner)?;
                let start = b.current_pos();
                b.emit(Op::CallBuiltin(ops::AWAIT, 1), 0);
                self.mark_pos(b, start, *pos, PosScope::Operation);
            }
            Expr::Sequence(items) => {
                for (i, it) in items.iter().enumerate() {
                    self.compile_expr(b, it)?;
                    if i + 1 < items.len() {
                        b.emit(Op::Pop, 0);
                    }
                }
            }
        }
        Ok(())
    }

    fn compile_template(
        &mut self,
        b: &mut ChunkBuilder,
        quasis: &[String],
        exprs: &[Expr],
    ) -> Result<(), String> {
        let mut n = 0;
        for (i, q) in quasis.iter().enumerate() {
            let k = b.add_constant(Value::str(q));
            b.emit(Op::LoadConst(k), 0);
            n += 1;
            if i < exprs.len() {
                self.compile_expr(b, &exprs[i])?;
                b.emit(Op::CallBuiltin(ops::TOSTR, 1), 0);
                n += 1;
            }
        }
        b.emit(Op::CallBuiltin(ops::MKSTR, argc(n)?), 0);
        Ok(())
    }

    /// Lower a tagged template to `TAG_TMPL`. Operand layout (matching
    /// `builtins::b_tag_tmpl`): `[this, tag, n, m, site, cooked×n, raw×n,
    /// values×m]`, where `n = quasis.len()` and `m = exprs.len()`
    /// (`n == m + 1`).
    ///
    /// `this` is the tag's receiver. A tagged template IS a call (13.3.11.1
    /// evaluates the tag as a MemberExpression and passes its reference's base
    /// as the `this` argument), so ``o.m`a` `` runs `m` with `this === o` — it
    /// ran with `this` undefined, which broke every tag written as a method.
    /// `undefined` for a tag that is not a property reference.
    ///
    /// `site` is this site's ordinal in the compilation; the runtime caches the
    /// template object under it so a site evaluated twice hands back the same
    /// object.
    fn compile_tagged_template(
        &mut self,
        b: &mut ChunkBuilder,
        tag: &Expr,
        quasis: &[String],
        raws: &[String],
        exprs: &[Expr],
    ) -> Result<(), String> {
        match tag {
            // `o.m`…`` / `o?.m`…`` — the receiver stays on the stack under the
            // method, so both are evaluated exactly once.
            Expr::Member {
                object,
                property,
                optional: false,
                ..
            } if !matches!(**object, Expr::Super) => {
                self.compile_expr(b, object)?; // [o]
                b.emit(Op::Dup, 0); // [o, o]
                let (get, _) = self.emit_property_name(b, property);
                b.emit(Op::CallBuiltin(get, 2), 0); // [o, f]
            }
            _ => {
                b.emit(Op::LoadUndef, 0);
                self.compile_expr(b, tag)?;
            }
        }
        let n = quasis.len();
        let m = exprs.len();
        let site = self.tmpl_sites;
        self.tmpl_sites += 1;
        b.emit(Op::LoadInt(n as i64), 0);
        b.emit(Op::LoadInt(m as i64), 0);
        b.emit(Op::LoadInt(site as i64), 0);
        for q in quasis {
            self.strlit(b, q); // cooked strings (heap)
        }
        for r in raws {
            self.strlit(b, r); // raw strings (heap)
        }
        for e in exprs {
            self.compile_expr(b, e)?; // substitution values
        }
        b.emit(Op::CallBuiltin(ops::TAG_TMPL, argc(5 + 2 * n + m)?), 0);
        Ok(())
    }

    fn compile_array(&mut self, b: &mut ChunkBuilder, items: &[Expr]) -> Result<(), String> {
        if items.iter().any(|e| matches!(e, Expr::Spread(_))) {
            // (tag, value) pairs; tag 1 = spread, tag 2 = elision. A spread
            // makes every later element's index a RUN-TIME quantity, so the
            // holes cannot be recorded from here — the tag carries the fact and
            // `BUILD_ARGS` marks them as it walks.
            for it in items {
                match it {
                    Expr::Spread(inner) => {
                        b.emit(Op::LoadInt(1), 0);
                        self.compile_expr(b, inner)?;
                    }
                    Expr::Hole => {
                        b.emit(Op::LoadInt(2), 0);
                        b.emit(Op::LoadUndef, 0);
                    }
                    _ => {
                        b.emit(Op::LoadInt(0), 0);
                        self.compile_expr(b, it)?;
                    }
                }
            }
            let at = b.current_pos();
            b.emit(Op::CallBuiltin(ops::BUILD_ARGS, argc(items.len() * 2)?), 0);
            // A spread over a non-iterable names the SOURCE: `[...o]` reports
            // `o is not iterable`. One op covers the whole literal, so the text
            // is recorded only when a SINGLE spread could have raised it —
            // with two, this cannot say which one did, and naming the wrong
            // expression is worse than rendering the value.
            let texts: Vec<Option<String>> = items
                .iter()
                .filter_map(|e| match e {
                    Expr::Spread(inner) => Some(callee_text(inner)),
                    _ => None,
                })
                .collect();
            // One op covers the whole literal, so a name can be recorded only
            // when every spread would produce the SAME one — with one spread
            // trivially, and with `[...o, ...o]` because either is the answer.
            // Two DIFFERENT sources cannot be told apart here, and naming the
            // wrong expression is worse than rendering the value.
            if let Some(first) = texts.first().cloned().flatten() {
                if texts.iter().all(|t| t.as_deref() == Some(first.as_str())) {
                    self.call_sites.push((at, first));
                }
            }
        } else if items.len() <= u8::MAX as usize {
            for it in items {
                self.compile_expr(b, it)?;
            }
            b.emit(Op::CallBuiltin(ops::MKARR, argc(items.len())?), 0);
            self.mark_literal_holes(b, items);
        } else {
            // A literal larger than one CallBuiltin's u8 arg count can hold (the
            // generated data tables in iconv-lite hit this): start from an empty
            // array and append each element with an indexed store, keeping the
            // array on the stack across iterations.
            b.emit(Op::CallBuiltin(ops::MKARR, 0), 0); // [arr]
            for (i, it) in items.iter().enumerate() {
                b.emit(Op::Dup, 0); // [arr, arr]
                b.emit(Op::LoadInt(i as i64), 0); // [arr, arr, i]
                self.compile_expr(b, it)?; // [arr, arr, i, val]
                b.emit(Op::CallBuiltin(ops::SETITEM, 3), 0); // -> [arr, val]
                b.emit(Op::Pop, 0); // [arr]
            }
            // After the writes: a `SETITEM` CLEARS the hole at the index it
            // writes, so marking has to come last.
            self.mark_literal_holes(b, items);
        }
        Ok(())
    }

    /// Emit a `MARK_HOLE` per elided position of a spread-free array literal,
    /// with the finished array on top of the stack. Emits nothing at all for the
    /// dense literals that are essentially every literal in real code.
    fn mark_literal_holes(&mut self, b: &mut ChunkBuilder, items: &[Expr]) {
        for (i, it) in items.iter().enumerate() {
            if !matches!(it, Expr::Hole) {
                continue;
            }
            b.emit(Op::Dup, 0); // [arr, arr]
            b.emit(Op::LoadInt(i as i64), 0); // [arr, arr, i]
            b.emit(Op::CallBuiltin(ops::MARK_HOLE, 2), 0); // [arr, undefined]
            b.emit(Op::Pop, 0); // [arr]
        }
    }

    fn compile_object(&mut self, b: &mut ChunkBuilder, props: &[Prop]) -> Result<(), String> {
        // (tag, key, val) triples for the data/spread props; tag 1 = ...spread.
        // Accessors are installed afterward via DEF_ACCESSOR.
        // An ACCESSOR keeps its slot in this list — with a tag of its own — so
        // the object enumerates it where the source declared it. The pair
        // `get`/`set` for one key contributes ONE slot.
        let mut seen_accessor: Vec<String> = Vec::new();
        let data: Vec<&Prop> = props
            .iter()
            .filter(|p| match p {
                Prop::Accessor { key, computed, .. } => {
                    // Only a literal key can be de-duplicated at compile time; a
                    // computed one is settled by `b_mkobj`'s `or_insert`.
                    let literal = match (key, computed) {
                        (Expr::Str(s), false) => Some(s.clone()),
                        _ => None,
                    };
                    match literal {
                        Some(k) if seen_accessor.contains(&k) => false,
                        Some(k) => {
                            seen_accessor.push(k);
                            true
                        }
                        None => true,
                    }
                }
                _ => true,
            })
            .collect();
        let has_spread = data.iter().any(|p| matches!(p, Prop::Spread(_)));
        // A spread-free literal with more triples than one CallBuiltin's u8 arg
        // count can hold (iconv-lite's generated codepage tables are 150+ keys)
        // is built incrementally: start empty, store each key, keeping the object
        // on the stack. Spread merges need the single-shot MKOBJ tag path, so
        // large-with-spread stays on it (a rare, genuine limitation).
        if data.len() * 3 > u8::MAX as usize && !has_spread {
            b.emit(Op::CallBuiltin(ops::MKOBJ, 0), 0); // [obj]
            for p in &data {
                if let Prop::KeyValue {
                    key,
                    value,
                    computed,
                } = p
                {
                    b.emit(Op::Dup, 0); // [obj, obj]
                    self.compile_expr(b, key)?;
                    b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0); // [obj, obj, key]
                    self.emit_keyed_value(b, key, value, *computed, member::METHOD)?;
                    b.emit(Op::CallBuiltin(ops::SETITEM, 3), 0); // -> [obj, val]
                    b.emit(Op::Pop, 0); // [obj]
                }
            }
            // The incremental path's accessors keep their trailing order: a
            // literal that large is a generated data table, and none carry one.
            return self.compile_object_accessors(b, props);
        }
        for p in &data {
            match p {
                Prop::KeyValue {
                    key,
                    value,
                    computed,
                } => {
                    // Tag 3 marks a METHOD DEFINITION, so `MKOBJ` can give it
                    // the literal as its `[[HomeObject]]`. It has to be decided
                    // HERE: a method assigned from elsewhere (`{ m: other.m }`)
                    // is an ordinary value whose home object was fixed where it
                    // was defined, and the runtime cannot tell the two apart
                    // from the value alone.
                    let defines_method = matches!(
                        value,
                        Expr::Function {
                            is_method: true,
                            ..
                        }
                    );
                    // Tag 4 marks a COMPUTED key: `{ ["__proto__"]: v }` defines an own
                    // property (B.3.1 applies only to the literal `__proto__: v` form).
                    let tag = if defines_method {
                        3
                    } else if *computed {
                        4
                    } else {
                        0
                    };
                    b.emit(Op::LoadInt(tag), 0);
                    // Key coerces to a property key (Symbol-aware: a Symbol maps to
                    // its internal `@@…` key rather than a `String()` coercion).
                    self.compile_expr(b, key)?;
                    b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0);
                    self.emit_keyed_value(b, key, value, *computed, member::METHOD)?;
                }
                Prop::Spread(src) => {
                    b.emit(Op::LoadInt(1), 0);
                    self.compile_expr(b, src)?;
                    b.emit(Op::LoadUndef, 0);
                }
                // Reserve the accessor's enumeration slot; `DEF_ACCESSOR` below
                // installs the functions themselves.
                Prop::Accessor { key, computed, .. } => {
                    let _ = computed; // the key expression covers both forms
                    b.emit(Op::LoadInt(2), 0);
                    self.compile_expr(b, key)?;
                    b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0);
                    b.emit(Op::LoadUndef, 0);
                }
            }
        }
        b.emit(Op::CallBuiltin(ops::MKOBJ, argc(data.len() * 3)?), 0); // [obj]
        self.compile_object_accessors(b, props)
    }

    /// Install any getter/setter accessors of an object literal onto the object
    /// left on the stack (shared by the single-shot and incremental build paths).
    fn compile_object_accessors(
        &mut self,
        b: &mut ChunkBuilder,
        props: &[Prop],
    ) -> Result<(), String> {
        for p in props {
            if let Prop::Accessor {
                key,
                computed,
                is_getter,
                func,
            } = p
            {
                if *computed {
                    self.compile_expr(b, key)?;
                    b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0);
                } else if let Expr::Str(s) = key {
                    self.name_const(b, s);
                } else {
                    self.compile_expr(b, key)?;
                    b.emit(Op::CallBuiltin(ops::PROPKEY, 1), 0);
                }
                let kind = if *is_getter { member::GET } else { member::SET };
                b.emit(Op::LoadInt(kind), 0);
                // `{ get g(){} }` names the getter `get g` (10.2.9 step 4 via
                // 13.2.5.5). A COMPUTED accessor key is the one member position
                // whose key is not still reachable on the stack here — `kind`
                // sits between it and the function — so it keeps the empty name.
                if *computed {
                    self.compile_expr(b, func)?;
                } else if let Expr::Str(s) = key {
                    self.compile_expr(b, func)?;
                    let prefix = if *is_getter { "get" } else { "set" };
                    self.infer_name(b, func, &format!("{prefix} {s}"));
                } else {
                    self.compile_expr(b, func)?;
                }
                b.emit(Op::CallBuiltin(ops::DEF_ACCESSOR, 4), 0);
            }
        }
        Ok(())
    }

    fn compile_logical(
        &mut self,
        b: &mut ChunkBuilder,
        op: LogicalOp,
        l: &Expr,
        r: &Expr,
    ) -> Result<(), String> {
        self.compile_expr(b, l)?;
        b.emit(Op::Dup, 0);
        let test_op = match op {
            LogicalOp::And | LogicalOp::Or => ops::TRUTHY,
            LogicalOp::Nullish => ops::NULLISH,
        };
        b.emit(Op::CallBuiltin(test_op, 1), 0);
        let jump = match op {
            LogicalOp::And => b.emit(Op::JumpIfFalse(0), 0), // false -> keep left
            LogicalOp::Or => b.emit(Op::JumpIfTrue(0), 0),   // true -> keep left
            LogicalOp::Nullish => b.emit(Op::JumpIfFalse(0), 0), // not-nullish -> keep left
        };
        b.emit(Op::Pop, 0); // drop left, evaluate right
        self.compile_expr(b, r)?;
        let end = b.current_pos();
        b.patch_jump(jump, end);
        Ok(())
    }

    /// `target op= value` with the target reference evaluated exactly ONCE.
    ///
    /// The parser hands the operator over instead of rewriting `a op= b` into
    /// `a = a op b`; that rewrite duplicated the target subtree, so every side
    /// effect in it ran twice (`o[k()] += 1` called `k` twice, and the logical
    /// forms called it twice even when they short-circuited and never wrote).
    /// The duplication could not be repaired downstream: after the rewrite,
    /// `o[k()] += 1` and the genuinely-twice-calling `o[k()] = o[k()] + 1` are
    /// the same tree.
    ///
    /// For a property target the reference is the pair `[recv, key]`, which
    /// `Dup2` copies for the read while the originals serve for the write. An
    /// identifier target has no reference to preserve — reading a name twice
    /// has no observable effect — so it keeps the simple lowering.
    fn compile_compound_assign(
        &mut self,
        b: &mut ChunkBuilder,
        target: &Expr,
        aop: AssignOp,
        value: &Expr,
    ) -> Result<(), String> {
        // The reference: leave `[recv, key]` on the stack, and report which
        // builtin pair reads and writes through it.
        let (get, set) = match target {
            // `super.x op= v` has no `[recv, key]` pair to keep: `super` is not
            // a value. Reading it twice is unobservable, so it takes the
            // identifier lowering (`super.x = super.x op v`).
            Expr::Member { object, .. } | Expr::Index { object, .. }
                if matches!(**object, Expr::Super) =>
            {
                return self.compile_compound_ident(b, target, aop, value);
            }
            Expr::Member {
                object, property, ..
            } => {
                self.compile_expr(b, object)?; // [recv]
                self.emit_property_name(b, property) // [recv, name]
            }
            Expr::Index { object, index, .. } => {
                self.compile_expr(b, object)?; // [recv]
                self.compile_expr(b, index)?; // [recv, idx]
                (ops::GETITEM, ops::SETITEM)
            }
            // An identifier (or anything else `compile_bind` accepts): no
            // reference to preserve, so read it, combine, and bind the result.
            _ => return self.compile_compound_ident(b, target, aop, value),
        };
        b.emit(Op::Dup2, 0); // [recv, key, recv, key]
        b.emit(Op::CallBuiltin(get, 2), 0); // [recv, key, old]
        match aop {
            AssignOp::Binary(op) => {
                self.emit_compound_binop(b, op, value)?; // [recv, key, new]
                b.emit(Op::CallBuiltin(set, 3), 0); // [new]
            }
            AssignOp::Logical(lop) => {
                // Short-circuit: the write is skipped entirely when the old
                // value already decides the result. That is the case the
                // duplicating desugaring got most visibly wrong — it evaluated
                // the target a second time to perform a write that the spec
                // says never happens.
                b.emit(Op::Dup, 0); // [recv, key, old, old]
                let test_op = match lop {
                    LogicalOp::And | LogicalOp::Or => ops::TRUTHY,
                    LogicalOp::Nullish => ops::NULLISH,
                };
                b.emit(Op::CallBuiltin(test_op, 1), 0); // [recv, key, old, cond]
                let skip = match lop {
                    LogicalOp::And => b.emit(Op::JumpIfFalse(0), 0), // falsy -> keep old
                    LogicalOp::Or => b.emit(Op::JumpIfTrue(0), 0),   // truthy -> keep old
                    LogicalOp::Nullish => b.emit(Op::JumpIfFalse(0), 0), // non-nullish -> keep old
                };
                b.emit(Op::Pop, 0); // drop old: [recv, key]
                self.compile_expr(b, value)?; // [recv, key, rhs]
                b.emit(Op::CallBuiltin(set, 3), 0); // [rhs]
                let done = b.emit(Op::Jump(0), 0);
                // Short-circuit landing: `[recv, key, old]` has to become
                // `[old]` with no write. There is no "drop the two below the
                // top", so the old value is rotated under and the reference
                // popped out from beneath it.
                let short = b.current_pos();
                b.patch_jump(skip, short);
                b.emit(Op::Rot, 0); // [key, old, recv]
                b.emit(Op::Pop, 0); // [key, old]
                b.emit(Op::Swap, 0); // [old, key]
                b.emit(Op::Pop, 0); // [old]
                let end = b.current_pos();
                b.patch_jump(done, end);
            }
        }
        Ok(())
    }

    /// `x op= value` for an identifier target: the name may be read twice with
    /// no observable difference, so this keeps the pre-existing desugaring.
    fn compile_compound_ident(
        &mut self,
        b: &mut ChunkBuilder,
        target: &Expr,
        aop: AssignOp,
        value: &Expr,
    ) -> Result<(), String> {
        let rebuilt = match aop {
            AssignOp::Binary(op) => {
                Expr::Binary(op, Box::new(target.clone()), Box::new(value.clone()))
            }
            AssignOp::Logical(lop) => {
                Expr::Logical(lop, Box::new(target.clone()), Box::new(value.clone()))
            }
        };
        self.compile_expr(
            b,
            &Expr::Assign {
                target: Box::new(target.clone()),
                op: None,
                value: Box::new(rebuilt),
            },
        )
    }

    /// The old value is already on the stack; compile `rhs` and combine the two
    /// with `op`, leaving one value in their place.
    ///
    /// This mirrors [`Self::compile_binary`], which cannot be reused because it
    /// compiles both operands itself — and for the bitwise family it pushes an
    /// operator TAG *below* them, which is why those arms slide the tag under
    /// the already-present old value rather than simply emitting it.
    fn emit_compound_binop(
        &mut self,
        b: &mut ChunkBuilder,
        op: BinOp,
        rhs: &Expr,
    ) -> Result<(), String> {
        let bitwise = match op {
            BinOp::BitAnd => Some(bop::BITAND),
            BinOp::BitOr => Some(bop::BITOR),
            BinOp::BitXor => Some(bop::BITXOR),
            BinOp::Shl => Some(bop::SHL),
            BinOp::Shr => Some(bop::SHR),
            BinOp::UShr => Some(bop::USHR),
            _ => None,
        };
        if let Some(tag) = bitwise {
            b.emit(Op::LoadInt(tag), 0); // [old, tag]
            b.emit(Op::Swap, 0); // [tag, old]
            self.compile_expr(b, rhs)?; // [tag, old, rhs]
            b.emit(Op::CallBuiltin(ops::BINOP, 3), 0);
            return Ok(());
        }
        self.compile_expr(b, rhs)?; // [old, rhs]
        match op {
            BinOp::Add => b.emit(Op::Add, 0),
            BinOp::Sub => b.emit(Op::Sub, 0),
            BinOp::Mul => b.emit(Op::Mul, 0),
            BinOp::Mod => b.emit(Op::Mod, 0),
            // `/` and `**` are builtins rather than the native ops, for the same
            // reason `compile_binary` routes them that way: fusevm's division
            // answers `Undef` on a zero divisor and its `pow` is IEEE-754.
            BinOp::Div => b.emit(Op::CallBuiltin(ops::DIV, 2), 0),
            BinOp::Pow => b.emit(Op::CallBuiltin(ops::POW, 2), 0),
            // No other operator has an `op=` spelling.
            _ => return Err(format!("unsupported compound assignment operator {op:?}")),
        };
        Ok(())
    }

    fn compile_unary(&mut self, b: &mut ChunkBuilder, op: UnOp, e: &Expr) -> Result<(), String> {
        match op {
            UnOp::Neg => {
                self.compile_expr(b, e)?;
                b.emit(Op::Negate, 0);
            }
            UnOp::Not => {
                self.compile_condition(b, e)?;
                b.emit(Op::LogNot, 0);
            }
            UnOp::Pos => {
                b.emit(Op::LoadInt(unop::POS), 0);
                self.compile_expr(b, e)?;
                b.emit(Op::CallBuiltin(ops::UNARY, 2), 0);
            }
            UnOp::BitNot => {
                b.emit(Op::LoadInt(unop::BITNOT), 0);
                self.compile_expr(b, e)?;
                b.emit(Op::CallBuiltin(ops::UNARY, 2), 0);
            }
            UnOp::TypeOf => {
                // `typeof <bare ident>` must NOT throw when the name is unbound —
                // JS returns "undefined". Route a plain identifier through a
                // non-throwing name read; any other operand evaluates normally.
                if let Expr::Ident(n) = e {
                    // A slotted local is always bound by the time it is read
                    // (that is rule 3 of the slot analysis), so there is no
                    // unbound case for `TYPEOF_NAME` to absorb.
                    if let Some(slot) = self.slot_of(n) {
                        b.emit(Op::GetSlot(slot), 0);
                        b.emit(Op::CallBuiltin(ops::TYPEOF, 1), 0);
                        return Ok(());
                    }
                    self.name_const(b, n);
                    let op = if self.with_depth > 0 {
                        ops::WITH_TYPEOF
                    } else {
                        ops::TYPEOF_NAME
                    };
                    b.emit(Op::CallBuiltin(op, 1), 0);
                } else {
                    self.compile_expr(b, e)?;
                    b.emit(Op::CallBuiltin(ops::TYPEOF, 1), 0);
                }
            }
            UnOp::Void => {
                self.compile_expr(b, e)?;
                b.emit(Op::Pop, 0);
                b.emit(Op::LoadUndef, 0);
            }
            // STRICT mode turns a refused delete into a TypeError (13.5.1.2
            // step 5.b). Strictness is static, so it rides along as a third
            // operand rather than being looked up at run time — and the error
            // is raised where the key and the receiver are both still in hand,
            // which a compiler-side check after the Bool could not manage.
            UnOp::Delete if self.strict && matches!(e, Expr::Ident(_)) => {
                // 13.5.1.1: `delete x` on a plain name is an early error in
                // strict code, whatever `x` is bound to.
                return Err(
                    "SyntaxError: Delete of an unqualified identifier in strict mode.".to_string(),
                );
            }
            // `delete a?.b.c`: the operand is an optional chain, and a
            // short-circuit anywhere along it makes the whole `delete` evaluate
            // to `true` without touching any object (13.5.1.2 step 1 — the
            // OptionalExpression evaluates to `undefined`, not a Reference).
            UnOp::Delete if Self::spine_has_optional(e) => {
                self.opt_chain.push(Vec::new());
                let r = self.compile_delete_target(b, e);
                let pending = self.opt_chain.pop().unwrap_or_default();
                r?;
                let jdone = b.emit(Op::Jump(0), 0);
                let short = b.current_pos();
                for j in pending {
                    b.patch_jump(j, short);
                }
                // A short-circuit lands with `undefined` on the stack.
                b.emit(Op::Pop, 0);
                b.emit(Op::LoadTrue, 0);
                let end = b.current_pos();
                b.patch_jump(jdone, end);
            }
            UnOp::Delete => self.compile_delete_target(b, e)?,
        }
        Ok(())
    }

    /// Lower the operand of `delete`: a property reference deletes, anything
    /// else evaluates to `true`. Inside an open optional chain the LAST link's
    /// own `?.` parks its short-circuit in the chain frame like any other link.
    fn compile_delete_target(&mut self, b: &mut ChunkBuilder, e: &Expr) -> Result<(), String> {
        match e {
            // 13.5.1.1: an early error.
            Expr::Member { property, .. } if is_private(property) => {
                return Err("SyntaxError: Private fields can not be deleted".into());
            }
            Expr::Member {
                object,
                property,
                optional,
                ..
            } => {
                self.compile_expr(b, object)?;
                if *optional {
                    self.park_optional_guard(b);
                }
                self.name_const(b, property);
                self.emit_bool(b, self.strict);
                b.emit(Op::CallBuiltin(ops::DELPROP_NAME, 3), 0);
            }
            Expr::Index {
                object,
                index,
                optional,
                ..
            } => {
                self.compile_expr(b, object)?;
                if *optional {
                    self.park_optional_guard(b);
                }
                self.compile_off_spine(b, index)?;
                self.emit_bool(b, self.strict);
                b.emit(Op::CallBuiltin(ops::DELITEM, 3), 0);
            }
            Expr::Ident(_) => {
                b.emit(Op::LoadTrue, 0);
            }
            // 13.5.1.2 step 2: a non-Reference operand is still EVALUATED —
            // `delete f()` calls `f` — and the result is `true`.
            _ => {
                self.compile_expr(b, e)?;
                b.emit(Op::Pop, 0);
                b.emit(Op::LoadTrue, 0);
            }
        }
        Ok(())
    }

    /// Emit a `?.` guard whose short-circuit jump belongs to the innermost open
    /// chain frame. Only called with a frame open.
    fn park_optional_guard(&mut self, b: &mut ChunkBuilder) {
        let j = self.emit_optional_guard(b);
        if let Some(frame) = self.opt_chain.last_mut() {
            frame.push(j);
        }
    }

    fn compile_binary(
        &mut self,
        b: &mut ChunkBuilder,
        op: BinOp,
        l: &Expr,
        r: &Expr,
    ) -> Result<(), String> {
        // Native fast path (JIT-traceable); the numeric hook supplies JS
        // semantics for non-number operands.
        macro_rules! native {
            ($opc:expr) => {{
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit($opc, 0);
                return Ok(());
            }};
        }
        match op {
            BinOp::Add => native!(Op::Add),
            BinOp::Sub => native!(Op::Sub),
            BinOp::Mul => native!(Op::Mul),
            BinOp::Div => {
                // NOT native `Op::Div`: fusevm returns `Undef` for a zero divisor,
                // but JS needs `x/0 === ±Infinity` / `0/0 === NaN`, so `/` is a
                // builtin (fusevm's own documented pattern for non-default `/`).
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit(Op::CallBuiltin(ops::DIV, 2), 0);
                return Ok(());
            }
            BinOp::Mod => native!(Op::Mod),
            // NOT native `Op::Pow`, for the same reason `/` is a builtin above:
            // fusevm's is IEEE-754 `pow`, where `(-1) ** Infinity` and `1 ** NaN`
            // come back 1 rather than the spec's NaN.
            BinOp::Pow => {
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit(Op::CallBuiltin(ops::POW, 2), 0);
                return Ok(());
            }
            BinOp::Lt => native!(Op::NumLt),
            BinOp::Le => native!(Op::NumLe),
            BinOp::Gt => native!(Op::NumGt),
            BinOp::Ge => native!(Op::NumGe),
            BinOp::EqEqEq => {
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit(Op::CallBuiltin(ops::STRICT_EQ, 2), 0);
            }
            BinOp::NeEqEq => {
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit(Op::CallBuiltin(ops::STRICT_EQ, 2), 0);
                b.emit(Op::LogNot, 0);
            }
            BinOp::EqEq => {
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit(Op::CallBuiltin(ops::LOOSE_EQ, 2), 0);
            }
            BinOp::NeEq => {
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit(Op::CallBuiltin(ops::LOOSE_EQ, 2), 0);
                b.emit(Op::LogNot, 0);
            }
            BinOp::In => {
                // `#x in obj` asks for the private name `#x` is bound to.
                let op = match l {
                    Expr::Ident(n) if is_private(n) => ops::PRIVATE_IN,
                    _ => ops::CONTAINS,
                };
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit(Op::CallBuiltin(op, 2), 0);
            }
            BinOp::InstanceOf => {
                self.compile_expr(b, l)?;
                self.compile_expr(b, r)?;
                b.emit(Op::CallBuiltin(ops::INSTANCEOF, 2), 0);
            }
            BinOp::BitAnd => self.emit_bitwise(b, bop::BITAND, l, r)?,
            BinOp::BitOr => self.emit_bitwise(b, bop::BITOR, l, r)?,
            BinOp::BitXor => self.emit_bitwise(b, bop::BITXOR, l, r)?,
            BinOp::Shl => self.emit_bitwise(b, bop::SHL, l, r)?,
            BinOp::Shr => self.emit_bitwise(b, bop::SHR, l, r)?,
            BinOp::UShr => self.emit_bitwise(b, bop::USHR, l, r)?,
        }
        Ok(())
    }

    fn emit_bitwise(
        &mut self,
        b: &mut ChunkBuilder,
        tag: i64,
        l: &Expr,
        r: &Expr,
    ) -> Result<(), String> {
        b.emit(Op::LoadInt(tag), 0);
        self.compile_expr(b, l)?;
        self.compile_expr(b, r)?;
        b.emit(Op::CallBuiltin(ops::BINOP, 3), 0);
        Ok(())
    }

    fn compile_update(
        &mut self,
        b: &mut ChunkBuilder,
        op: UpdateOp,
        prefix: bool,
        target: &Expr,
    ) -> Result<(), String> {
        // `NUM_STEP(tag, old)` computes `ToNumeric(old)` and `old ± 1` preserving
        // the operand's numeric type — so `x++` on a BigInt stays a BigInt
        // (`+old`/`old + 1` would throw the mix error). It pushes the coerced old
        // value and returns the new value: stack `[tag, old]` → `[oldN, new]`.
        let tag = if matches!(op, UpdateOp::Inc) { 1 } else { -1 };
        // A slot that provably holds a Number needs none of that: `ToNumeric`
        // is the identity on it and `Number ± 1` is a Number, so the whole
        // update is `GetSlot`, a native `Add`, and `SetSlot`. This is what takes
        // the last `CallBuiltin` out of a counting loop's body — and with it the
        // reason fusevm's tiers decline the loop.
        if let Expr::Ident(n) = target {
            // `c++` on a `const` is an assignment and throws like one. The
            // numeric fast path below writes the slot directly, and the general
            // path reaches the check through `compile_bind`, so this has to come
            // before both — otherwise `const c = 1; c++` silently incremented a
            // constant while `c = 2` correctly threw.
            if self.slots.consts.contains(n) {
                self.throw_const_assignment(b);
                return Ok(());
            }
            if let Some(slot) = self.numeric_slot_of(n) {
                b.emit(Op::GetSlot(slot), 0); // [old]
                if !prefix {
                    b.emit(Op::Dup, 0); // [old, old]
                }
                b.emit(Op::LoadFloat(tag as f64), 0);
                b.emit(Op::Add, 0); // [ (old,) new ]
                if prefix {
                    b.emit(Op::Dup, 0); // [new, new]
                }
                b.emit(Op::SetSlot(slot), 0); // stores, leaves the yielded value
                return Ok(());
            }
        }
        b.emit(Op::LoadInt(tag), 0);
        self.compile_expr(b, target)?; // [tag, old]
        b.emit(Op::CallBuiltin(ops::NUM_STEP, 2), 0); // [oldN, new]
        if prefix {
            // ++x: discard oldN, store new, yield new.
            b.emit(Op::Swap, 0); // [new, oldN]
            b.emit(Op::Pop, 0); // [new]
            b.emit(Op::Dup, 0); // [new, new]
            self.compile_bind(b, target, BindMode::Assign)?; // stores new -> [new]
        } else {
            // x++: store new, yield oldN.
            self.compile_bind(b, target, BindMode::Assign)?; // stores new -> [oldN]
        }
        Ok(())
    }

    fn compile_member(
        &mut self,
        b: &mut ChunkBuilder,
        object: &Expr,
        property: &str,
        optional: bool,
    ) -> Result<(), String> {
        // `super.prop` — read a data/accessor property off the parent prototype.
        if matches!(object, Expr::Super) {
            self.name_const(b, property);
            b.emit(Op::CallBuiltin(ops::SUPER_GET, 1), 0);
            return Ok(());
        }
        self.compile_expr(b, object)?;
        if optional {
            let jshort = self.emit_optional_guard(b);
            let (get, _) = self.emit_property_name(b, property);
            b.emit(Op::CallBuiltin(get, 2), 0);
            // Inside a chain the jump belongs to the chain's end, not to this
            // link's — otherwise the rest of the chain runs on the `undefined`
            // the short-circuit just produced.
            match self.opt_chain.last_mut() {
                Some(frame) => frame.push(jshort),
                None => {
                    let end = b.current_pos();
                    b.patch_jump(jshort, end);
                }
            }
        } else {
            let (get, _) = self.emit_property_name(b, property);
            b.emit(Op::CallBuiltin(get, 2), 0);
        }
        Ok(())
    }

    fn compile_index(
        &mut self,
        b: &mut ChunkBuilder,
        object: &Expr,
        index: &Expr,
        optional: bool,
    ) -> Result<(), String> {
        // `super[expr]` READ — the computed twin of `super.prop`, which
        // `compile_member` handles. Without it `super` compiled as a value and
        // the read went against `undefined`.
        if matches!(object, Expr::Super) {
            self.compile_expr(b, index)?;
            b.emit(Op::CallBuiltin(ops::SUPER_GET, 1), 0);
            return Ok(());
        }
        self.compile_expr(b, object)?;
        if optional {
            let jshort = self.emit_optional_guard(b);
            self.compile_off_spine(b, index)?;
            b.emit(Op::CallBuiltin(ops::GETITEM, 2), 0);
            match self.opt_chain.last_mut() {
                Some(frame) => frame.push(jshort),
                None => {
                    let end = b.current_pos();
                    b.patch_jump(jshort, end);
                }
            }
        } else {
            self.compile_off_spine(b, index)?;
            b.emit(Op::CallBuiltin(ops::GETITEM, 2), 0);
        }
        Ok(())
    }

    /// For an optional access: object on TOS. If nullish, replace with undefined
    /// and jump over the access. Returns the jump index to patch to the end.
    // ── block scopes ─────────────────────────────────────────────────────
    /// Enter a block scope: `let`/`const` declared after this point die at the
    /// matching [`Self::emit_pop_scope`].
    /// Push a literal boolean.
    fn emit_bool(&self, b: &mut ChunkBuilder, v: bool) {
        b.emit(if v { Op::LoadTrue } else { Op::LoadFalse }, 0);
    }

    fn emit_push_scope(&mut self, b: &mut ChunkBuilder) {
        b.emit(Op::CallBuiltin(ops::PUSH_SCOPE, 0), 0);
        b.emit(Op::Pop, 0);
        self.scope_depth += 1;
    }

    fn emit_pop_scope(&mut self, b: &mut ChunkBuilder) {
        b.emit(Op::CallBuiltin(ops::POP_SCOPE, 0), 0);
        b.emit(Op::Pop, 0);
        self.scope_depth -= 1;
    }

    /// Replace the innermost scope with a copy of its bindings — the per-iteration
    /// environment that makes each `for (let i …)` pass capture its own `i`.
    fn emit_copy_scope(&self, b: &mut ChunkBuilder) {
        b.emit(Op::CallBuiltin(ops::COPY_SCOPE, 0), 0);
        b.emit(Op::Pop, 0);
    }

    /// Close and drop every for-of/for-in iterator between here and `target`
    /// depth. A jump to an OUTER loop abandons the inner loops, and their
    /// iterators are parked on the VM stack, so they must be popped (running a
    /// generator's `finally` / the iterator protocol's `.return()`) or the outer
    /// `FORITER` would read the wrong stack slot.
    /// Close every iterator this chunk has parked, with a value already on top
    /// of the stack that must survive: the iterators sit UNDER it, so each one
    /// is swapped up, closed, and its result dropped.
    /// Build the chunk being emitted and hand the host its call-site table. Every
    /// chunk goes through here so a site is registered exactly once, under the
    /// `op_hash` `build()` computes.
    fn finish_chunk(&mut self, b: ChunkBuilder) -> Chunk {
        let sites = std::mem::take(&mut self.call_sites);
        let mut yields = std::mem::take(&mut self.yield_sites);
        let events = std::mem::take(&mut self.iter_events);
        let marks = std::mem::take(&mut self.pos_marks);
        let mut chunk = b.build();
        for m in marks {
            let range = m.start..m.end;
            match m.scope {
                PosScope::Statement => {
                    for line in chunk.lines[range].iter_mut().filter(|l| **l == 0) {
                        *line = m.pos;
                    }
                }
                PosScope::Operation => {
                    let op = range.rev().find(|&i| {
                        matches!(chunk.ops[i], Op::CallBuiltin(..)) && chunk.lines[i] == 0
                    });
                    if let Some(i) = op {
                        chunk.lines[i] = m.pos;
                    }
                }
            }
        }
        // Every builtin call inside a `for…of` / `for…in` body can raise, and a
        // raise abandons the iterators parked beneath it. The depth recorded
        // per yield op is what closes them there; the same table answers for
        // any other op once it is filled in here.
        if !events.is_empty() {
            let known: std::collections::HashSet<usize> =
                yields.iter().map(|(ip, _)| *ip).collect();
            let mut at = 0;
            let mut depth = 0;
            for (ip, op) in chunk.ops.iter().enumerate() {
                while at < events.len() && events[at].0 <= ip {
                    depth = events[at].1;
                    at += 1;
                }
                if depth > 0 && matches!(op, Op::CallBuiltin(..)) && !known.contains(&ip) {
                    yields.push((ip, depth));
                }
            }
        }
        crate::host::register_call_sites(chunk.op_hash, sites);
        crate::host::register_yield_sites(chunk.op_hash, yields);
        chunk
    }

    /// Record that the parked-iterator depth is now `self.iter_depth`, from the
    /// next op to be emitted onward.
    fn note_iter_depth(&mut self, b: &ChunkBuilder) {
        self.iter_events.push((b.current_pos(), self.iter_depth));
    }

    /// Place the ops emitted since `start` at source position `pos` — see
    /// [`PosScope`] for which of them.
    fn mark_pos(&mut self, b: &ChunkBuilder, start: usize, pos: Pos, scope: PosScope) {
        let end = b.current_pos();
        if pos != 0 && end > start {
            self.pos_marks.push(PosMark {
                start,
                end,
                pos,
                scope,
            });
        }
    }

    /// Record the callee's source text for the call op just emitted at `at`, so
    /// a `TypeError` raised there can name the callee the way V8 does. Nothing
    /// is recorded for a shape `callee_text` declines to print.
    fn note_call_site(&mut self, at: usize, callee: &Expr) {
        if let Some(text) = callee_text(callee) {
            self.call_sites.push((at, text));
        }
    }

    fn emit_close_iters_under_value(&self, b: &mut ChunkBuilder) {
        for _ in 0..self.iter_depth {
            b.emit(Op::Swap, 0); // [.., iter, val] -> [.., val, iter]
            b.emit(Op::CallBuiltin(ops::ITER_CLOSE, 1), 0); // -> [.., val, result]
            b.emit(Op::Pop, 0); // -> [.., val]
        }
    }

    fn emit_close_iters(&self, b: &mut ChunkBuilder, target: usize) {
        for _ in target..self.iter_depth {
            b.emit(Op::CallBuiltin(ops::ITER_CLOSE, 1), 0);
            b.emit(Op::Pop, 0);
        }
    }

    /// Close every block scope between here and `target` depth, without changing
    /// the compile-time depth (the jump that follows leaves this code path).
    fn emit_unwind_scopes(&self, b: &mut ChunkBuilder, target: usize) {
        for _ in target..self.scope_depth {
            b.emit(Op::CallBuiltin(ops::POP_SCOPE, 0), 0);
            b.emit(Op::Pop, 0);
        }
    }

    /// Raise a `break`/`continue` whose target loop is outside this chunk.
    fn emit_signal_jump(&mut self, b: &mut ChunkBuilder, op: u16, label: Option<&str>) {
        self.name_const(b, label.unwrap_or(""));
        b.emit(Op::CallBuiltin(op, 1), 0);
        b.emit(Op::Pop, 0);
        self.chunk_signals = true;
    }

    /// Emit the `SIG_UNWIND` dispatch that runs right after a `TRY` (or after a
    /// loop that may still hold a signal for an outer labeled loop): route a
    /// pending `break`/`continue` to the enclosing loop's exit/continue target, or
    /// halt the chunk so a `return` (or a signal for a loop further out) keeps
    /// propagating.
    fn emit_signal_dispatch(&mut self, b: &mut ChunkBuilder) {
        // `break` lands on the innermost enclosing context, `continue` on the
        // innermost one that CATCHES it — a `switch` catches `break` but not
        // `continue`, so the two targets are resolved INDEPENDENTLY. Either may be
        // absent from this chunk, in which case a signal of that kind keeps
        // travelling outward. (`cont` implies `brk`: a continue-catching loop is
        // itself breakable, so it can never sit above the innermost context.)
        let brk = self
            .loops
            .len()
            .checked_sub(1)
            .filter(|i| *i >= self.chunk_loop_base);
        let cont = self
            .loops
            .iter()
            .rposition(|c| c.catches_continue)
            .filter(|i| *i >= self.chunk_loop_base);
        let tag_of = |i: Option<usize>, loops: &[LoopCtx]| match i {
            Some(i) => loops[i]
                .label
                .clone()
                .unwrap_or_else(|| unwind::PLAIN_LOOP.to_string()),
            None => unwind::NO_LOOP.to_string(),
        };
        let brk_tag = tag_of(brk, &self.loops);
        let cont_tag = tag_of(cont, &self.loops);
        self.name_const(b, &brk_tag);
        self.name_const(b, &cont_tag);
        b.emit(Op::CallBuiltin(ops::SIG_UNWIND, 2), 0); // [code]
        let Some(idx) = brk else {
            // Nothing in this chunk can catch the signal; `SIG_UNWIND` already
            // halted the chunk, so just drop its code.
            b.emit(Op::Pop, 0);
            return;
        };
        b.emit(Op::Dup, 0);
        b.emit(Op::LoadInt(unwind::BREAK), 0);
        b.emit(Op::CallBuiltin(ops::STRICT_EQ, 2), 0);
        let jb = b.emit(Op::JumpIfTrue(0), 0);
        let jc = cont.map(|_| {
            b.emit(Op::Dup, 0);
            b.emit(Op::LoadInt(unwind::CONTINUE), 0);
            b.emit(Op::CallBuiltin(ops::STRICT_EQ, 2), 0);
            b.emit(Op::JumpIfTrue(0), 0)
        });
        b.emit(Op::Pop, 0); // no signal: drop the code and fall through
        let jafter = b.emit(Op::Jump(0), 0);
        // The landing pads leave every block scope and iterator opened between
        // here and the target, exactly as the plain compiler-resolved `break` /
        // `continue` does. Skipping this leaked a scope onto the frame, so the
        // NEXT `let`/`const` at that level bound in a dead child env and became
        // invisible to any closure created afterwards.
        let (brk_scope, brk_iter) = (self.loops[idx].break_depth, self.loops[idx].iter_depth);
        let brk_land = b.current_pos();
        b.emit(Op::Pop, 0);
        self.emit_unwind_scopes(b, brk_scope);
        self.emit_close_iters(b, brk_iter);
        let brk_jump = b.emit(Op::Jump(0), 0);
        let cont_jump = jc.map(|_| {
            let (cs, ci) = cont
                .map(|i| (self.loops[i].continue_depth, self.loops[i].iter_depth))
                .unwrap_or((self.scope_depth, self.iter_depth));
            let cont_land = b.current_pos();
            b.emit(Op::Pop, 0);
            self.emit_unwind_scopes(b, cs);
            self.emit_close_iters(b, ci);
            (cont_land, b.emit(Op::Jump(0), 0))
        });
        let after = b.current_pos();
        b.patch_jump(jb, brk_land);
        if let (Some(jc), Some((cont_land, _))) = (jc, cont_jump) {
            b.patch_jump(jc, cont_land);
        }
        b.patch_jump(jafter, after);
        self.loops[idx].breaks.push(brk_jump);
        if let (Some(cont_idx), Some((_, cj))) = (cont, cont_jump) {
            self.loops[cont_idx].continues.push(cj);
        }
    }

    /// Whether `e` is a link in an optional chain that short-circuits — i.e.
    /// walking the SPINE (a member's object, an index's object, a call's
    /// callee) reaches a `?.`. An argument or a computed index is not on the
    /// spine: `a?.b[c?.d]` is two chains, not one.
    fn spine_has_optional(e: &Expr) -> bool {
        match e {
            Expr::Member {
                object, optional, ..
            } => *optional || Self::spine_has_optional(object),
            Expr::Index {
                object, optional, ..
            } => *optional || Self::spine_has_optional(object),
            Expr::Call { func, optional, .. } => *optional || Self::spine_has_optional(func),
            _ => false,
        }
    }

    /// Lower `e` as the ROOT of an optional chain: every `?.` inside its spine
    /// parks a jump, and all of them land here, past the whole chain.
    fn compile_chain_root(&mut self, b: &mut ChunkBuilder, e: &Expr) -> Result<(), String> {
        self.opt_chain.push(Vec::new());
        let r = self.compile_expr(b, e);
        let pending = self.opt_chain.pop().unwrap_or_default();
        r?;
        let end = b.current_pos();
        for j in pending {
            b.patch_jump(j, end);
        }
        Ok(())
    }

    /// Lower `e` with the enclosing chain SUSPENDED, so a `?.` inside it forms
    /// its own chain. Used for the parts that are not on the spine — call
    /// arguments and a computed index.
    fn compile_off_spine(&mut self, b: &mut ChunkBuilder, e: &Expr) -> Result<(), String> {
        let saved = std::mem::take(&mut self.opt_chain);
        let r = self.compile_expr(b, e);
        self.opt_chain = saved;
        r
    }

    fn emit_optional_guard(&mut self, b: &mut ChunkBuilder) -> usize {
        b.emit(Op::Dup, 0);
        b.emit(Op::CallBuiltin(ops::NULLISH, 1), 0);
        let jnull = b.emit(Op::JumpIfFalse(0), 0); // not nullish -> continue access
                                                   // nullish: drop object, push undefined, jump to end.
        b.emit(Op::Pop, 0);
        b.emit(Op::LoadUndef, 0);
        let jend = b.emit(Op::Jump(0), 0);
        let cont = b.current_pos();
        b.patch_jump(jnull, cont);
        jend
    }

    /// `callee?.(args)` — the CALLEE itself may be nullish, in which case the whole
    /// call short-circuits to `undefined` without evaluating the arguments. A
    /// method callee (`obj.m?.()`) must still be invoked with `this === obj`, so it
    /// is dispatched through `m.call(obj, …)` / `m.apply(obj, …)`.
    fn compile_optional_call(
        &mut self,
        b: &mut ChunkBuilder,
        func: &Expr,
        args: &[Expr],
    ) -> Result<(), String> {
        let has_spread = args.iter().any(|a| matches!(a, Expr::Spread(_)));
        if let Expr::Member {
            object,
            property,
            optional: obj_optional,
            ..
        } = func
        {
            let jobj = if matches!(**object, Expr::Super) {
                // `super.m?.()`: looked up past the home object, called on `this`.
                b.emit(Op::CallBuiltin(ops::THIS, 0), 0); // [this]
                self.compile_member(b, object, property, false)?; // [this, fn]
                None
            } else {
                self.compile_expr(b, object)?; // [recv]
                let jobj = obj_optional.then(|| self.emit_optional_guard(b));
                b.emit(Op::Dup, 0); // [recv, recv]
                let (get, _) = self.emit_property_name(b, property); // [recv, recv, name]
                b.emit(Op::CallBuiltin(get, 2), 0); // [recv, fn]
                jobj
            };
            // Nullish callee: drop both the method and the receiver.
            b.emit(Op::Dup, 0);
            b.emit(Op::CallBuiltin(ops::NULLISH, 1), 0);
            let jlive = b.emit(Op::JumpIfFalse(0), 0);
            b.emit(Op::Pop, 0);
            b.emit(Op::Pop, 0);
            b.emit(Op::LoadUndef, 0);
            let jend = b.emit(Op::Jump(0), 0);
            let live = b.current_pos();
            b.patch_jump(jlive, live);
            // [recv, fn] -> fn.call(recv, …) / fn.apply(recv, argsArray)
            let via = if has_spread { "apply" } else { "call" };
            self.name_const(b, via); // [recv, fn, via]
            b.emit(Op::Rot, 0); // [fn, via, recv]
            let extra = if has_spread {
                self.compile_spread_args(b, args)?; // [fn, via, recv, argsArray]
                1
            } else {
                for a in args {
                    self.compile_expr(b, a)?;
                }
                args.len()
            };
            b.emit(Op::CallBuiltin(ops::CALL_METHOD, argc(3 + extra)?), 0);
            match self.opt_chain.last_mut() {
                Some(frame) => {
                    frame.push(jend);
                    if let Some(j) = jobj {
                        frame.push(j);
                    }
                }
                None => {
                    let end = b.current_pos();
                    b.patch_jump(jend, end);
                    if let Some(j) = jobj {
                        b.patch_jump(j, end);
                    }
                }
            }
            return Ok(());
        }
        // `recv[expr]?.(…)` — the optional-call form of a COMPUTED member. Same
        // receiver rule as `recv.name?.(…)` above; only the key differs, being
        // known at run time rather than compile time. This used to fall through
        // to the plain-callee path below and lose `this`, so `o['self']?.()`
        // threw where `o.self?.()` worked.
        if let Expr::Index {
            object,
            index,
            optional: obj_optional,
            ..
        } = func
        {
            let jobj = if matches!(**object, Expr::Super) {
                b.emit(Op::CallBuiltin(ops::THIS, 0), 0); // [this]
                self.compile_index(b, object, index, false)?; // [this, fn]
                None
            } else {
                self.compile_expr(b, object)?; // [recv]
                let jobj = obj_optional.then(|| self.emit_optional_guard(b));
                b.emit(Op::Dup, 0); // [recv, recv]
                self.compile_expr(b, index)?; // [recv, recv, key]
                b.emit(Op::CallBuiltin(ops::GETITEM, 2), 0); // [recv, fn]
                jobj
            };
            b.emit(Op::Dup, 0);
            b.emit(Op::CallBuiltin(ops::NULLISH, 1), 0);
            let jlive = b.emit(Op::JumpIfFalse(0), 0);
            b.emit(Op::Pop, 0);
            b.emit(Op::Pop, 0);
            b.emit(Op::LoadUndef, 0);
            let jend = b.emit(Op::Jump(0), 0);
            let live = b.current_pos();
            b.patch_jump(jlive, live);
            let via = if has_spread { "apply" } else { "call" };
            self.name_const(b, via); // [recv, fn, via]
            b.emit(Op::Rot, 0); // [fn, via, recv]
            let extra = if has_spread {
                self.compile_spread_args(b, args)?;
                1
            } else {
                for a in args {
                    self.compile_expr(b, a)?;
                }
                args.len()
            };
            b.emit(Op::CallBuiltin(ops::CALL_METHOD, argc(3 + extra)?), 0);
            match self.opt_chain.last_mut() {
                Some(frame) => {
                    frame.push(jend);
                    if let Some(j) = jobj {
                        frame.push(j);
                    }
                }
                None => {
                    let end = b.current_pos();
                    b.patch_jump(jend, end);
                    if let Some(j) = jobj {
                        b.patch_jump(j, end);
                    }
                }
            }
            return Ok(());
        }
        // Plain callee (`f?.()`): evaluate it, guard, then call with no
        // receiver — a bare expression has none to keep.
        self.compile_expr(b, func)?;
        let jend = self.emit_optional_guard(b);
        if has_spread {
            self.compile_spread_args(b, args)?;
            b.emit(Op::CallBuiltin(ops::APPLY, 2), 0);
        } else {
            for a in args {
                self.compile_expr(b, a)?;
            }
            b.emit(Op::CallBuiltin(ops::CALL_VALUE, argc(1 + args.len())?), 0);
        }
        let end = b.current_pos();
        b.patch_jump(jend, end);
        Ok(())
    }

    fn compile_call(
        &mut self,
        b: &mut ChunkBuilder,
        func: &Expr,
        args: &[Expr],
        optional: bool,
    ) -> Result<(), String> {
        if optional {
            return self.compile_optional_call(b, func, args);
        }
        // `import(specifier[, options])` in a script (13.3.10): the ES module
        // loader, resolving against the running file — the `__filename` the
        // CommonJS wrapper (or the entry script) binds. Module code never
        // reaches here: `esm::lower` passes its own filename instead.
        if matches!(func, Expr::Ident(n) if n == "import") {
            if args.is_empty()
                || args.len() > 2
                || args.iter().any(|a| matches!(a, Expr::Spread(_)))
            {
                return Err("SyntaxError: Unexpected token ')'".to_string());
            }
            let filename = Expr::Ident("__filename".into());
            let referrer = Expr::Conditional {
                test: Box::new(Expr::Binary(
                    BinOp::EqEqEq,
                    Box::new(Expr::Unary(UnOp::TypeOf, Box::new(filename.clone()))),
                    Box::new(Expr::Str("string".into())),
                )),
                cons: Box::new(filename),
                alt: Box::new(Expr::Undefined),
            };
            let mut full = vec![args[0].clone(), referrer];
            full.extend(args.get(1).cloned());
            return self.compile_call(b, &Expr::Ident(crate::esm::IMPORT_FN.into()), &full, false);
        }
        let has_spread = args.iter().any(|a| matches!(a, Expr::Spread(_)));
        match func {
            // `super(...args)` — invoke the parent constructor on the current
            // `this` (SUPER_CALL runs the parent ctor + this class's field inits).
            Expr::Super => {
                // A `...spread` has to be EXPANDED here as it is at every other
                // call site: compiling it as an ordinary expression passed the
                // spread OBJECT as one argument, so `super(...[1, 2])` gave the
                // parent the array and left its second parameter undefined.
                if has_spread {
                    self.compile_spread_args(b, args)?;
                    b.emit(Op::CallBuiltin(ops::SUPER_CALL_SPREAD, 1), 0);
                    return Ok(());
                }
                for a in args {
                    self.compile_expr(b, a)?;
                }
                b.emit(Op::CallBuiltin(ops::SUPER_CALL, argc(args.len())?), 0);
                return Ok(());
            }
            // `super.method(...args)` — resolve the parent method, call it bound to
            // the current `this` via `method.call(this, ...args)`.
            Expr::Member {
                object, property, ..
            } if matches!(**object, Expr::Super) => {
                self.name_const(b, property);
                b.emit(Op::CallBuiltin(ops::SUPER_GET, 1), 0); // [method]
                                                               // With a spread the argument count is not static, so the call
                                                               // goes through `apply` with a run-time array rather than `call`
                                                               // with a fixed run. Compiling the spread as an ordinary
                                                               // argument handed the parent method the array itself.
                if has_spread {
                    self.name_const(b, "apply"); // [method, "apply"]
                    b.emit(Op::CallBuiltin(ops::THIS, 0), 0); // [method, "apply", this]
                    self.compile_spread_args(b, args)?; // [..., argsArray]
                    b.emit(Op::CallBuiltin(ops::CALL_METHOD, 4), 0);
                    return Ok(());
                }
                self.name_const(b, "call"); // [method, "call"]
                b.emit(Op::CallBuiltin(ops::THIS, 0), 0); // [method, "call", this]
                                                          // `method.call(this, ...args)`: compile args and dispatch as a
                                                          // method call named "call".
                for a in args {
                    self.compile_expr(b, a)?;
                }
                b.emit(Op::CallBuiltin(ops::CALL_METHOD, argc(3 + args.len())?), 0);
                return Ok(());
            }
            Expr::Member {
                object,
                property,
                optional,
                ..
            } => {
                self.compile_expr(b, object)?;
                // `obj?.method(...)`: if `obj` is nullish, short-circuit the whole
                // call to `undefined` (skip the method name, args, and dispatch).
                let jshort = if *optional {
                    Some(self.emit_optional_guard(b))
                } else {
                    None
                };
                if is_private(property) {
                    // `PrivateGet`, then a call with the receiver as `this`.
                    b.emit(Op::Dup, 0); // [recv, recv]
                    let (get, _) = self.emit_property_name(b, property);
                    b.emit(Op::CallBuiltin(get, 2), 0); // [recv, fn]
                    b.emit(Op::Swap, 0); // [fn, recv]
                    if has_spread {
                        self.compile_spread_args(b, args)?; // [fn, recv, argsArray]
                        b.emit(Op::CallBuiltin(ops::APPLY_THIS, 3), 0);
                    } else {
                        for a in args {
                            self.compile_off_spine(b, a)?;
                        }
                        let at = b.emit(Op::CallBuiltin(ops::CALL_THIS, argc(2 + args.len())?), 0);
                        self.note_call_site(at, func);
                    }
                } else if has_spread {
                    self.name_const(b, property);
                    self.compile_spread_args(b, args)?; // [recv, name, argsArray]
                    b.emit(Op::CallBuiltin(ops::APPLY_METHOD, 3), 0);
                } else {
                    self.name_const(b, property);
                    // Arguments are not on the chain's spine: a `?.` inside one
                    // is its own chain and must not jump past this call.
                    for a in args {
                        self.compile_off_spine(b, a)?;
                    }
                    let at = b.emit(Op::CallBuiltin(ops::CALL_METHOD, argc(2 + args.len())?), 0);
                    self.note_call_site(at, func);
                }
                if let Some(j) = jshort {
                    match self.opt_chain.last_mut() {
                        Some(frame) => frame.push(j),
                        None => {
                            let end = b.current_pos();
                            b.patch_jump(j, end);
                        }
                    }
                }
            }
            // `super[expr](args)` — the computed twin of `super.m(args)` above.
            // The dotted form was handled and this was not, so it fell through
            // to the ordinary computed-call path, which compiled `super` as a
            // value and dispatched on that.
            Expr::Index { object, index, .. } if matches!(**object, Expr::Super) => {
                self.compile_expr(b, index)?; // [name]
                b.emit(Op::CallBuiltin(ops::SUPER_GET, 1), 0); // [method]
                self.name_const(b, "call"); // [method, "call"]
                b.emit(Op::CallBuiltin(ops::THIS, 0), 0); // [method, "call", this]
                for a in args {
                    self.compile_expr(b, a)?;
                }
                b.emit(Op::CallBuiltin(ops::CALL_METHOD, argc(3 + args.len())?), 0);
                return Ok(());
            }
            Expr::Index {
                object,
                index,
                optional,
                ..
            } => {
                // recv[expr](args) — evaluate as a method via computed name.
                self.compile_expr(b, object)?; // [recv]
                                               // `recv?.[expr](...)`: short-circuit to `undefined` when nullish.
                let jshort = if *optional {
                    Some(self.emit_optional_guard(b))
                } else {
                    None
                };
                // 13.3.6 EvaluateCall: the receiver of `recv[expr](...)` is
                // `recv`, exactly as for `recv.name(...)`. This used to read the
                // function with GETITEM, DROP the receiver, and call the value
                // with no `this` — the comment called it "approximated", and it
                // silently produced wrong answers rather than errors:
                //
                //     const o = {x: 42, f() { return this.x }};
                //     o.f()      // 42
                //     o['f']()   // undefined      <- was
                //     c['m']()   // TypeError      <- on a class instance
                //
                // CALL_METHOD/APPLY_METHOD take the name off the STACK, so a
                // computed key dispatches through the same path a static one
                // does and keeps the receiver.
                self.compile_expr(b, index)?; // [recv, name]
                if has_spread {
                    self.compile_spread_args(b, args)?; // [recv, name, argsArray]
                    b.emit(Op::CallBuiltin(ops::APPLY_METHOD, 3), 0);
                } else {
                    for a in args {
                        self.compile_off_spine(b, a)?;
                    }
                    let at = b.emit(Op::CallBuiltin(ops::CALL_METHOD, argc(2 + args.len())?), 0);
                    self.note_call_site(at, func);
                }
                if let Some(j) = jshort {
                    let end = b.current_pos();
                    b.patch_jump(j, end);
                }
            }
            // Inside `with` the callee may be a method of the object, which is
            // then its `this`: resolve `[fn, this]` and call with both.
            Expr::Ident(n) if self.with_depth > 0 && n != "eval" => {
                self.name_const(b, n);
                b.emit(Op::CallBuiltin(ops::WITH_FN, 1), 0); // [fn, this]
                if has_spread {
                    self.compile_spread_args(b, args)?;
                    b.emit(Op::CallBuiltin(ops::APPLY_THIS, 3), 0);
                } else {
                    for a in args {
                        self.compile_expr(b, a)?;
                    }
                    let at = b.emit(Op::CallBuiltin(ops::CALL_THIS, argc(2 + args.len())?), 0);
                    self.note_call_site(at, func);
                }
            }
            // A slotted callee has no name to resolve at run time: it falls
            // through to the value path below, which reads the slot and calls
            // through `CALL_VALUE`.
            Expr::Ident(n) if self.slot_of(n).is_none() => {
                self.name_const(b, n);
                if has_spread {
                    self.compile_spread_args(b, args)?; // [name, argsArray]
                                                        // Resolve name to a value, then APPLY.
                    b.emit(Op::Swap, 0); // [argsArray, name]
                    b.emit(Op::CallBuiltin(ops::GETLOCAL, 1), 0); // [argsArray, fn]
                    b.emit(Op::Swap, 0); // [fn, argsArray]
                    b.emit(Op::CallBuiltin(ops::APPLY, 2), 0);
                } else {
                    for a in args {
                        self.compile_expr(b, a)?;
                    }
                    let at = b.emit(Op::CallBuiltin(ops::CALL, argc(1 + args.len())?), 0);
                    self.note_call_site(at, func);
                }
            }
            _ => {
                self.compile_expr(b, func)?;
                if has_spread {
                    self.compile_spread_args(b, args)?;
                    b.emit(Op::CallBuiltin(ops::APPLY, 2), 0);
                } else {
                    for a in args {
                        self.compile_expr(b, a)?;
                    }
                    let at = b.emit(Op::CallBuiltin(ops::CALL_VALUE, argc(1 + args.len())?), 0);
                    self.note_call_site(at, func);
                }
            }
        }
        Ok(())
    }

    /// Build a flat args array from a mix of plain args and `...spread` args.
    fn compile_spread_args(&mut self, b: &mut ChunkBuilder, args: &[Expr]) -> Result<(), String> {
        for a in args {
            match a {
                // Tag 3, not 1: a spread in a CALL argument list reports a
                // non-iterable differently from one in an ARRAY LITERAL, and
                // `BUILD_ARGS` serves both. Node names the missing protocol
                // here (`Spread syntax requires ...`) and the VALUE there.
                Expr::Spread(inner) => {
                    b.emit(Op::LoadInt(3), 0);
                    self.compile_expr(b, inner)?;
                }
                _ => {
                    b.emit(Op::LoadInt(0), 0);
                    self.compile_expr(b, a)?;
                }
            }
        }
        b.emit(Op::CallBuiltin(ops::BUILD_ARGS, argc(args.len() * 2)?), 0);
        Ok(())
    }

    fn compile_new(
        &mut self,
        b: &mut ChunkBuilder,
        callee: &Expr,
        args: &[Expr],
    ) -> Result<(), String> {
        self.compile_expr(b, callee)?;
        // A `...spread` argument has to be EXPANDED into the argument list. A
        // plain `compile_expr` of one yields the spread object itself, so
        // `new C(...[1, 2])` passed the array as a single argument.
        if args.iter().any(|a| matches!(a, Expr::Spread(_))) {
            // `compile_spread_args` emits its own `BUILD_ARGS`, leaving the flat
            // argument array on the stack above the constructor.
            self.compile_spread_args(b, args)?;
            let at = b.emit(Op::CallBuiltin(ops::NEW_SPREAD, 2), 0);
            self.note_call_site(at, callee);
            return Ok(());
        }
        for a in args {
            self.compile_expr(b, a)?;
        }
        let at = b.emit(Op::CallBuiltin(ops::NEW, argc(1 + args.len())?), 0);
        self.note_call_site(at, callee);
        Ok(())
    }
}

/// A prologue statement applying a parameter default: `if (name === undefined)
/// name = default;`.
fn default_stmt(name: &str, default: &Expr) -> Stmt {
    Stmt::from(StmtKind::If {
        test: Expr::Binary(
            BinOp::EqEqEq,
            Box::new(Expr::Ident(name.to_string())),
            Box::new(Expr::Undefined),
        ),
        cons: Box::new(Stmt::from(StmtKind::Expr(Expr::Assign {
            target: Box::new(Expr::Ident(name.to_string())),
            op: None,
            value: Box::new(default.clone()),
        }))),
        alt: None,
    })
}

/// Every name a `var` binds inside one function scope, in source order.
///
/// Descends through block-scoped constructs, because `var` is not block-scoped,
/// and stops at a nested `function` declaration, whose body is its own scope.
/// Function *expressions* and arrows are inside `Expr`, which is not walked at
/// all: a `var` can only be introduced by a statement.
pub(crate) fn collect_var_names(s: &Stmt, out: &mut Vec<String>) {
    walk_var_targets(s, &mut |target, _| pattern_names(target, out));
}

/// [`collect_var_names`] with where each declaration is written.
fn collect_var_bindings(s: &Stmt, out: &mut Vec<Binding>) {
    walk_var_targets(s, &mut |target, bound| {
        out.extend(bindings_at(target, bound))
    });
}

/// What [`walk_var_targets`] calls per target: the target and its names'
/// positions (`ast::Declarator::bound`).
type VarTargetFn<'a> = dyn FnMut(&Expr, &[(String, Pos)]) + 'a;

/// Each `var` declaration target hoisting out of `s` — through blocks, loops,
/// `switch` and `try`, never into a function — with where its names are
/// written (nothing for a `for (var … of/in …)` head, which records none).
fn walk_var_targets(s: &Stmt, f: &mut VarTargetFn) {
    match &s.kind {
        StmtKind::Decl {
            kind: DeclKind::Var,
            decls,
        } => {
            for d in decls {
                f(&d.target, &d.bound);
            }
        }
        StmtKind::Block(body) => body.iter().for_each(|s| walk_var_targets(s, f)),
        StmtKind::If { cons, alt, .. } => {
            walk_var_targets(cons, f);
            if let Some(a) = alt {
                walk_var_targets(a, f);
            }
        }
        StmtKind::While { body, .. }
        | StmtKind::With { body, .. }
        | StmtKind::DoWhile { body, .. }
        | StmtKind::Labeled { body, .. } => walk_var_targets(body, f),
        StmtKind::For { init, body, .. } => {
            if let Some(i) = init {
                walk_var_targets(i, f);
            }
            walk_var_targets(body, f);
        }
        StmtKind::ForOf {
            decl_kind,
            target,
            body,
            ..
        }
        | StmtKind::ForIn {
            decl_kind,
            target,
            body,
            ..
        } => {
            if *decl_kind == Some(DeclKind::Var) {
                f(target, &[]);
            }
            walk_var_targets(body, f);
        }
        StmtKind::Switch { cases, .. } => {
            for c in cases {
                c.body.iter().for_each(|s| walk_var_targets(s, f));
            }
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            block.iter().for_each(|s| walk_var_targets(s, f));
            if let Some((_, body)) = handler {
                // The catch PARAMETER is block-scoped to the handler, so it is
                // not collected; a `var` in the handler body still hoists.
                body.iter().for_each(|s| walk_var_targets(s, f));
            }
            if let Some(fin) = finalizer {
                fin.iter().for_each(|s| walk_var_targets(s, f));
            }
        }
        _ => {}
    }
}

/// The binding names a declaration target introduces, destructuring included.
pub(crate) fn pattern_names(target: &Expr, out: &mut Vec<String>) {
    match target {
        Expr::Ident(n) => {
            if !out.iter().any(|x| x == n) {
                out.push(n.clone());
            }
        }
        Expr::Array(items) => items.iter().for_each(|i| pattern_names(i, out)),
        Expr::Object(props) => {
            for p in props {
                match p {
                    Prop::KeyValue { value, .. } => pattern_names(value, out),
                    Prop::Spread(e) => pattern_names(e, out),
                    Prop::Accessor { .. } => {}
                }
            }
        }
        // `[a = 1]` / `{a: b = 1}` — the binding is the target, not the default.
        Expr::Assign { target, .. } => pattern_names(target, out),
        Expr::Spread(inner) => pattern_names(inner, out),
        // A member target (`[obj.x] = …`) assigns a property, binding nothing.
        _ => {}
    }
}

/// How node renders the SOURCE of a failed object destructuring: `const {w} =
/// v` names `v`. Only the forms whose text can be reproduced exactly are
/// rendered; anything else answers `None` and the caller falls back to the
/// ordinary property-read error rather than inventing a rendering.
fn destructure_source_text(e: &Expr) -> Option<String> {
    Some(match e {
        Expr::Null => "null".into(),
        Expr::Undefined => "undefined".into(),
        Expr::Ident(n) => n.clone(),
        // A LITERAL names itself: `const [x] = 5` is `5 is not iterable`. An
        // OBJECT literal is named too, but by shape rather than by text — empty
        // renders `{}` and anything else `{(intermediate value)}`, which is
        // what V8 calls a value with no source name.
        Expr::Number(n) => crate::host::fmt_number(*n),
        Expr::True => "true".into(),
        Expr::False => "false".into(),
        Expr::Object(props) if props.is_empty() => "{}".into(),
        Expr::Object(_) => "{(intermediate value)}".into(),
        Expr::Member {
            object,
            property,
            optional: false,
            ..
        } => format!("{}.{property}", destructure_source_text(object)?),
        Expr::Index {
            object,
            index,
            optional: false,
            ..
        } if matches!(**index, Expr::Number(_) | Expr::Ident(_)) => format!(
            "{}[{}]",
            destructure_source_text(object)?,
            destructure_source_text(index)?
        ),
        Expr::Call {
            func,
            optional: false,
            ..
        } => format!("{}(...)", destructure_source_text(func)?),
        Expr::Await(..) => "(intermediate value)".into(),
        _ => return None,
    })
}

/// The names of the slots a destructured parameter arrives in, without and with
/// a default. The `.` keeps them out of reach of source text.
const PARAM_SLOT: &str = ".param";
const DEFAULTED_PARAM_SLOT: &str = ".dparam";

/// Every name a binding pattern introduces, in source order — one for a plain
/// identifier, and the leaves of an object or array pattern otherwise.
fn binding_names(target: &Expr) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(e: &Expr, out: &mut Vec<String>) {
        match e {
            Expr::Ident(n) => out.push(n.clone()),
            Expr::Assign { target, .. } => walk(target, out),
            Expr::Spread(inner) => walk(inner, out),
            Expr::Array(items) => items.iter().for_each(|i| walk(i, out)),
            Expr::Object(props) => {
                for p in props {
                    match p {
                        Prop::KeyValue { value, .. } => walk(value, out),
                        Prop::Spread(inner) => walk(inner, out),
                        Prop::Accessor { .. } => {}
                    }
                }
            }
            _ => {}
        }
    }
    walk(target, &mut out);
    out
}
