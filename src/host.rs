//! The JavaScript object heap and runtime, reached from fusevm through
//! registered builtins (`register_builtin`) and the strict numeric hook.
//!
//! node-js owns no VM and no JIT: the compiler lowers JS to `fusevm::Chunk`, and
//! every JS-specific operation the VM can't do natively is a builtin call that
//! lands here. Local variables live in `Rc<RefCell>` environments chained
//! parent-to-child, so a nested function/closure captures its enclosing scope by
//! reference.
//!
//! Value representation:
//!   - immediate: `Value::Float` (every JS number — one IEEE-754 f64 type),
//!     `Value::Bool` (true/false), `Value::Undef` (undefined);
//!   - heap `Value::Obj(u32)` handles: string, array, object, function,
//!     builtin-namespace, and the canonical `null` — the reference types.

use fusevm::{Chunk, NumOp, VMResult, Value, VM};
use indexmap::IndexMap;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

/// A unit of I/O work handed from a background I/O thread to the main-thread
/// event loop. It is a boxed closure so `host.rs` stays agnostic of `net`/`http`:
/// the I/O thread captures only plain `Send` data (bytes, ids, `TcpStream`s) and
/// the closure runs the JS-touching dispatch on the main thread (where the
/// thread-local host lives). I/O threads NEVER touch the host directly.
pub type IoTask = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// Builtin ids emitted by the compiler and registered on every VM. The compiler
/// (`compiler.rs`) and the handler table (`builtins.rs::install`) must agree on
/// these exactly.
pub mod ops {
    pub const GETLOCAL: u16 = 1; // [name] -> value (scope-chain read)
    pub const SETLOCAL: u16 = 2; // [name, value] -> value (assignment)
    pub const DECLARE: u16 = 3; // [name, value] -> value (let/const/var into current scope)
    pub const DELNAME: u16 = 4; // [name]
    pub const GETATTR: u16 = 5; // [recv, name] -> value (member .x)
    pub const SETATTR: u16 = 6; // [recv, name, value]
    pub const GETITEM: u16 = 7; // [recv, idx] -> value (computed [k])
    pub const SETITEM: u16 = 8; // [recv, idx, value]
    pub const DELITEM: u16 = 9; // [recv, idx] -> Bool (delete obj[k])
    pub const MKSTR: u16 = 10; // [parts...] -> str (concat)
    pub const MKARR: u16 = 11; // [items...] -> array
    pub const MKOBJ: u16 = 12; // [tag,k,v,...] -> object (tag 1 = ...spread of k)
    pub const CALL: u16 = 13; // [name, args...] -> resolve name & call
    pub const CALL_METHOD: u16 = 14; // [recv, name, args...]
    pub const CALL_VALUE: u16 = 15; // [callable, args...]
    pub const NEW: u16 = 16; // [ctor, args...] -> instance
    pub const TRUTHY: u16 = 17; // [v] -> Bool (JS truthiness)
    pub const TOSTR: u16 = 18; // [v] -> str via String(v)
    pub const MKFUNC: u16 = 19; // [func_id, defaults...] -> closure
    pub const GETITER: u16 = 20; // [iterable] -> iterator (left on stack)
    pub const FORITER: u16 = 21; // peek iterator -> pushes value + Bool(has_next)
    pub const FORIN_KEYS: u16 = 22; // [obj] -> array of enumerable keys
    pub const CONTAINS: u16 = 23; // [key, obj] -> Bool (`in`)
    pub const SIG_RETURN: u16 = 24; // [v] -> return v from the function
    pub const BINOP: u16 = 25; // [tag, a, b] -> bitwise/shift result (JS int32 semantics)
    pub const UNARY: u16 = 26; // [tag, v] -> unary +/~ result
    pub const STRICT_EQ: u16 = 27; // [a, b] -> Bool (===)
    pub const LOOSE_EQ: u16 = 28; // [a, b] -> Bool (==)
    pub const TYPEOF: u16 = 29; // [v] -> str
    pub const LOAD_NULL: u16 = 30; // [] -> the canonical null
    pub const THROW: u16 = 31; // [v] -> throw
    pub const TRY: u16 = 32; // [try_id] -> run a try/catch/finally block
    pub const NULLISH: u16 = 33; // [v] -> Bool (v is null or undefined)
    pub const UNPACK: u16 = 34; // [iterable, count, star] -> pushes count values
    pub const BUILD_ARGS: u16 = 35; // [tag,val,...] -> flat array (tag 1 = ...spread)
    pub const THIS: u16 = 36; // [] -> current `this`
    pub const INSTANCEOF: u16 = 37; // [a, b] -> Bool
    pub const DELPROP_NAME: u16 = 38; // [recv, name] -> Bool (delete obj.name)
    pub const APPLY: u16 = 39; // [callable, argsArray] -> call with spread args
    pub const APPLY_METHOD: u16 = 40; // [recv, name, argsArray] -> method call with spread
    pub const OBJ_REST: u16 = 41; // [obj, excludedKeys] -> object of remaining keys
    pub const DIV: u16 = 42; // [a, b] -> IEEE `a / b` (JS: x/0 = ±Infinity, 0/0 = NaN)
    pub const MKCLASS: u16 = 43; // [parent_or_undef, ctor_fn] -> class constructor value
    pub const DEF_MEMBER: u16 = 44; // [class, name, kind, is_static, fn] -> define method/get/set
    pub const SUPER_CALL: u16 = 45; // [args...] -> invoke parent ctor on `this`, then init fields
    pub const SUPER_GET: u16 = 46; // [name] -> resolve `super.name` (method up the parent chain)
    pub const YIELD: u16 = 47; // [v] -> suspend the running generator, yield v
    pub const PROPKEY: u16 = 48; // [v] -> property-key string (Symbol -> internal key, else String())
    pub const NEW_TARGET: u16 = 49; // [] -> the current frame's new.target (undefined if not `new`)
    pub const DEF_FIELD: u16 = 50; // [class, name, thunk] -> register an instance field initializer
    pub const AWAIT: u16 = 51; // [v] -> await v (suspend the async coroutine until v settles)
    pub const DEF_ACCESSOR: u16 = 52; // [obj, name, kind, fn] -> install a getter/setter on obj
    pub const DBG_LINE: u16 = 53; // [line] -> DAP statement marker (debug only)
    pub const MKBIGINT: u16 = 54; // [decimal_str] -> heap BigInt value
    pub const MKREGEX: u16 = 55; // [pattern, flags] -> heap RegExp value
    pub const TAG_TMPL: u16 = 56; // [tag, cooked..., raw..., n, values...] -> tagged-template call
    pub const GET_ASYNC_ITER: u16 = 57; // [iterable] -> async iterator (for-await-of)
    pub const ASYNC_STEP: u16 = 58; // [asyncIterator] -> Promise of {value, done}
    pub const NUM_STEP: u16 = 59; // [tag(±1), old] -> pushes ToNumeric(old), returns old±1 (type-preserving; BigInt-aware ++/--)
    pub const ITER_CLOSE: u16 = 60; // [iterator] -> close it (for-of break: run a generator's finally / call .return())
    pub const TYPEOF_NAME: u16 = 61; // [name] -> str; `typeof <ident>` reads the name WITHOUT throwing (unbound -> "undefined")
    pub const SIG_BREAK: u16 = 62; // [label|""] -> raise a Break signal and halt the chunk (break out of a `try`)
    pub const SIG_CONTINUE: u16 = 63; // [label|""] -> raise a Continue signal and halt the chunk
    pub const SIG_UNWIND: u16 = 64; // [tag] -> 0 none / 1 break here / 2 continue here; halts the chunk to propagate
    pub const PUSH_SCOPE: u16 = 65; // [] -> enter a fresh block scope (`let`/`const` live here)
    pub const POP_SCOPE: u16 = 66; // [] -> leave the innermost block scope
    pub const COPY_SCOPE: u16 = 67; // [] -> replace the innermost block scope with a COPY (per-iteration `let`)
    pub const DECLARE_VAR: u16 = 68; // [name, value] -> declare at FUNCTION scope, ignoring block scopes (`var`)
    pub const NAMED_EVAL: u16 = 69; // [key, kind, fn] -> fn; SetFunctionName for a COMPUTED key (kind picks the `get `/`set ` prefix)
    pub const POW: u16 = 70; // [a, b] -> JS `a ** b` (NOT native `Op::Pow`: IEEE pow answers 1 for `(-1) ** Infinity` and `1 ** NaN`)
    pub const DECLARE_CONST: u16 = 71; // [name, value] -> value; like DECLARE but the binding is IMMUTABLE (`const`)
    pub const MARK_HOLE: u16 = 72; // [arr, index] -> arr; record an ELIDED array-literal element
    pub const SETLOCAL_STRICT: u16 = 73; // [name, value] -> value; like SETLOCAL but an UNRESOLVABLE name throws ReferenceError instead of creating a global (strict-mode PutValue)
    pub const HOIST_VAR: u16 = 74; // [name] -> create the `var` binding as undefined IF ABSENT (hoisting)
    pub const FORIN_ALIVE: u16 = 75; // [obj, key] -> Bool; is `key` STILL an enumerable property of `obj`? (a `for-in` body may have deleted it)
    pub const HOIST_TDZ: u16 = 76; // [name] -> declare `name` in the CURRENT scope as UNINITIALIZED (the `let`/`const`/`class` temporal dead zone)
    pub const NEW_SPREAD: u16 = 77; // [ctor, argsArray] -> instance; `new C(...xs)`, where the argument list is built at run time
    pub const SUPER_CALL_SPREAD: u16 = 78; // [argsArray] -> invoke the parent ctor with a run-time argument list (`super(...xs)`)
    pub const SUPER_SET: u16 = 89; // [name, value] -> value; `super.name = value` (setter on the parent chain, else a data write on `this`)
    pub const YIELD_DELEGATE: u16 = 90; // [v] -> sent; `yield*`'s suspension: a forced return/throw is recorded for DELEGATE_STEP instead of raised
    pub const DELEGATE_STEP: u16 = 91; // [iterator, sent] -> [iterator, step]; one step of `yield*` applying next / throw / return to the delegate
    pub const CLASS_HERITAGE: u16 = 92; // [parent] -> parent; ClassDefinitionEvaluation 15.7.14 step 8: an `extends` value must be null or a constructor whose `prototype` is an object or null
    pub const MAP_ARGS: u16 = 80; // [names] -> undefined; alias a sloppy function's parameters (comma-joined) to its `arguments` object
    pub const WITH_PUSH: u16 = 81; // [obj] -> undefined; enter a `with` scope (ToObject; nullish throws)
    pub const WITH_GET: u16 = 82; // [name] -> value; like GETLOCAL, but a `with` object that has `name` answers first
    pub const WITH_SET: u16 = 83; // [name, value] -> value; like SETLOCAL, `with`-aware
    pub const WITH_SET_STRICT: u16 = 84; // [name, value] -> value; like SETLOCAL_STRICT, `with`-aware
    pub const WITH_TYPEOF: u16 = 85; // [name] -> str; like TYPEOF_NAME, `with`-aware
    pub const WITH_FN: u16 = 86; // [name] -> [fn, this]; the callee of `name(...)` and the `with` object that is its `this`
    pub const CALL_THIS: u16 = 87; // [callable, this, args...] -> call with an explicit `this`
    pub const APPLY_THIS: u16 = 88; // [callable, this, argsArray] -> call with an explicit `this` and spread args
    pub const PRIVATE_NAME: u16 = 93; // [text, class, brand] -> Int; declare a private name for this evaluation of the class
    pub const PRIVATE_GET: u16 = 94; // [recv, name] -> value; `recv.#x`
    pub const PRIVATE_SET: u16 = 95; // [recv, name, value] -> value; `recv.#x = value`
    pub const PRIVATE_IN: u16 = 96; // [name, obj] -> Bool; `#x in obj`
    pub const ITER_RESULT: u16 = 79; // [step] -> step; TypeError unless an object (`IteratorNext` step 3, after a `for await` step's await)
}

/// Per-call-site callee SOURCE TEXT, for the `TypeError` a failed call raises.
///
/// V8 reports the callee the way the source wrote it — `z.f is not a function`,
/// not `f is not a function` — by re-printing the AST of the call it was
/// evaluating. The text is therefore a static property of the SITE, so the
/// compiler records it once per call op and nothing is carried at run time: the
/// table is consulted only on the error path.
///
/// Keyed by the chunk's `op_hash` (which `ChunkBuilder::build` computes anyway)
/// paired with the op index. `op_hash` covers the op vector but not the name
/// pool, so two chunks that compile to the same ops with different names share a
/// key; the consequence is confined to which receiver text an error message
/// names, never to what a program does.
mod call_sites {
    use std::cell::RefCell;

    thread_local! {
        pub(super) static SITES: RefCell<rustc_hash::FxHashMap<(u64, usize), String>> =
            RefCell::new(rustc_hash::FxHashMap::default());
    }

    /// Record every call site of a freshly built chunk.
    pub fn register(op_hash: u64, sites: Vec<(usize, String)>) {
        if sites.is_empty() {
            return;
        }
        SITES.with(|m| {
            let mut m = m.borrow_mut();
            for (ip, text) in sites {
                m.insert((op_hash, ip), text);
            }
        });
    }

    /// The callee text recorded for the op at `ip` of the chunk `op_hash`.
    pub fn text(op_hash: u64, ip: usize) -> Option<String> {
        SITES.with(|m| m.borrow().get(&(op_hash, ip)).cloned())
    }

    pub fn clear() {
        SITES.with(|m| m.borrow_mut().clear());
    }
}

pub use call_sites::{clear as clear_call_sites, register as register_call_sites};

/// How many `for…of` / `yield*` iterators are parked on the VM stack at each
/// `yield` op, recorded by the compiler the same way callee text is.
///
/// A `.return()`/`.throw()` injected at a suspension point halts the generator's
/// chunk outright, which jumps past the loop exits that would have closed those
/// iterators — so the halt path has to close them itself, and this is how it
/// knows how many are there and that they are the top of the stack.
mod yield_sites {
    use std::cell::RefCell;

    thread_local! {
        pub(super) static DEPTHS: RefCell<rustc_hash::FxHashMap<(u64, usize), usize>> =
            RefCell::new(rustc_hash::FxHashMap::default());
    }

    pub fn register(op_hash: u64, sites: Vec<(usize, usize)>) {
        if sites.is_empty() {
            return;
        }
        DEPTHS.with(|m| {
            let mut m = m.borrow_mut();
            for (ip, depth) in sites {
                m.insert((op_hash, ip), depth);
            }
        });
    }

    pub fn depth(op_hash: u64, ip: usize) -> usize {
        DEPTHS.with(|m| m.borrow().get(&(op_hash, ip)).copied().unwrap_or(0))
    }

    pub fn clear() {
        DEPTHS.with(|m| m.borrow_mut().clear());
    }
}

pub use yield_sites::{clear as clear_yield_sites, register as register_yield_sites};

/// Every call site and yield site registered so far, as the cache stores them:
/// `(op_hash, ip)` keys with their recorded value.
///
/// The tables are built by the COMPILER (`finish_chunk`), so a run that loads a
/// program from the bytecode cache never fills them — and everything that reads
/// them silently degrades: a generator's parked `for…of`/`yield*` iterators are
/// not closed on an injected `.return()`, so their `finally` never runs, and a
/// `TypeError` loses the callee's source text. Storing them alongside the
/// program is what makes a cache hit behave like a compile.
pub type SiteTables = (Vec<((u64, usize), String)>, Vec<((u64, usize), usize)>);

/// Snapshot both registries.
pub fn site_tables() -> SiteTables {
    let calls = call_sites::SITES.with(|m| {
        m.borrow()
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect::<Vec<_>>()
    });
    let yields =
        yield_sites::DEPTHS.with(|m| m.borrow().iter().map(|(k, v)| (*k, *v)).collect::<Vec<_>>());
    (calls, yields)
}

/// Put a snapshot back — what a cache hit does in place of compiling.
pub fn restore_site_tables(t: &SiteTables) {
    call_sites::SITES.with(|m| {
        let mut m = m.borrow_mut();
        for (k, v) in &t.0 {
            m.insert(*k, v.clone());
        }
    });
    yield_sites::DEPTHS.with(|m| {
        let mut m = m.borrow_mut();
        for (k, v) in &t.1 {
            m.insert(*k, *v);
        }
    });
}

/// The number of loop iterators parked on the stack at the op currently
/// executing, for the abrupt-completion close in `b_yield`.
pub fn parked_iters(vm: &fusevm::VM) -> usize {
    yield_sites::depth(vm.chunk.op_hash, vm.ip.saturating_sub(1))
}

/// Rewrite a `<subject> is not a function` / `is not a constructor` message with
/// the SOURCE TEXT of the callee at the currently executing op, as V8 does.
///
/// `subject` is what the raising code named — the method name, or the callee's
/// rendered value. The message's own subject must END WITH it, which is the
/// guard that keeps an unrelated error raised deeper inside a native method from
/// being relabelled with this call's text. (A native dispatcher may prefix its
/// own receiver word, e.g. `map.get is not a function`, so the whole subject is
/// replaced rather than trimmed by length.)
///
/// Returns the message unchanged when no site was recorded, so a shape the
/// printer declines to print keeps the old wording rather than an invented one.
/// The source text recorded for the op currently executing, if any. `vm.ip` has
/// already advanced past it.
pub fn call_site_text(vm: &fusevm::VM) -> Option<String> {
    call_sites::text(vm.chunk.op_hash, vm.ip.saturating_sub(1))
}

pub fn name_call_site(vm: &fusevm::VM, subject: &str, msg: String) -> String {
    for tail in [
        " is not a function",
        " is not a constructor",
        " is not iterable",
    ] {
        let Some(head) = msg.strip_suffix(tail) else {
            continue;
        };
        // The prefix is the error class (`TypeError: `); the rest is the subject.
        // The FIRST separator, not the last: a rendered VALUE can contain one —
        // `{ a: 1 } is not iterable` split at the last `": "` left the subject
        // as `1 }`, which matched nothing and silently skipped the rename.
        let (prefix, found) = match head.find(": ") {
            Some(i) => (&head[..i + 2], &head[i + 2..]),
            None => ("", head),
        };
        if !found.ends_with(subject) {
            return msg;
        }
        // `vm.ip` has already advanced past the op being executed.
        let Some(text) = call_sites::text(vm.chunk.op_hash, vm.ip.saturating_sub(1)) else {
            return msg;
        };
        return format!("{prefix}{text}{tail}");
    }
    msg
}

/// `SIG_UNWIND` scope tags: what the emitting site is nested in.
pub mod unwind {
    /// No enclosing loop in this chunk — any pending signal propagates outward.
    pub const NO_LOOP: &str = "";
    /// An enclosing UNLABELED loop in this chunk.
    pub const PLAIN_LOOP: &str = "\u{0}";
    /// `SIG_UNWIND` result codes.
    pub const NONE: i64 = 0;
    pub const BREAK: i64 = 1;
    pub const CONTINUE: i64 = 2;
}

/// `DEF_MEMBER` member-kind tags.
pub mod member {
    pub const METHOD: i64 = 0;
    pub const GET: i64 = 1;
    pub const SET: i64 = 2;
    /// A static FIELD (`static x = 1`), which is a data property of the
    /// constructor rather than a method. Only distinguished from `METHOD` for a
    /// PRIVATE name, where the declaration must install the private element
    /// without tripping the brand check an ordinary write to `#x` gets — and
    /// where node's brand-check message words a field differently from a method.
    pub const STATIC_FIELD: i64 = 3;
}

/// Bitwise/shift op tags carried by `ops::BINOP` (JS ToInt32/ToUint32 rules).
pub mod binop {
    pub const BITAND: i64 = 0;
    pub const BITOR: i64 = 1;
    pub const BITXOR: i64 = 2;
    pub const SHL: i64 = 3;
    pub const SHR: i64 = 4;
    pub const USHR: i64 = 5;
}

/// Unary op tags carried by `ops::UNARY`.
pub mod unop {
    pub const POS: i64 = 0; // unary +
    pub const BITNOT: i64 = 1; // ~
}

// ── heap objects ───────────────────────────────────────────────────────────

/// A compiled function template: parameter shape + body chunk. Shared by every
/// closure created from the same function/arrow.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct FuncDef {
    pub name: String,
    /// Parameter binding templates (destructuring lowered by the compiler into
    /// the body prologue; here we only track the simple arg slots).
    pub params: Vec<ParamSlot>,
    pub chunk: Chunk,
    pub is_arrow: bool,
    /// True for a `function*`/`*method`/generator arrow: calling it builds a
    /// suspended generator instead of running the body.
    pub is_generator: bool,
    /// True for an `async` function/method/arrow: calling it drives a coroutine
    /// and returns a Promise; `await` inside suspends via the same yielder.
    pub is_async: bool,
    /// True when the function body (or the enclosing program) is strict. A
    /// SLOPPY function called with no receiver gets the GLOBAL object as
    /// `this`; a strict one keeps `undefined` (10.2.1.2 OrdinaryCallBindThis).
    #[serde(default)]
    pub strict: bool,
    /// True for a MethodDefinition (`{ m(){} }`, a class method/accessor). A
    /// non-generator method is not a constructor, so it owns no `prototype`.
    #[serde(default)]
    pub is_method: bool,
    /// True for a NAMED function *expression* (`const f = function fact(n) {…}`):
    /// the closure gets an extra environment binding its own name to itself, so
    /// the body can recurse through that name even when the outer binding differs.
    #[serde(default)]
    pub self_name: bool,
    /// The definition's byte range in its script (`(0, 0)`: none), for
    /// `Function.prototype.toString` (20.2.3.5).
    #[serde(default)]
    pub span: (u32, u32),
    /// The host `scripts` entry `span` indexes, set when the program loads.
    #[serde(default)]
    pub script: Option<u32>,
}

/// One parameter slot. `name` is the simple bound name; a destructuring pattern
/// is lowered to a synthetic `.arg{i}` name plus body prologue code.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ParamSlot {
    pub name: String,
    /// True for the `...rest` collector.
    pub rest: bool,
    /// True if this slot has a default expression (applied in the body prologue).
    pub has_default: bool,
}

thread_local! {
    /// The source position of the op in the innermost frame that is calling
    /// out right now — see [`set_op_pos`].
    static OP_POS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Record that the innermost frame is executing the op at source position
/// `pos` (`0`: unknown, ignored) — called by every op that can run user code
/// (the calls, `new`, and the property reads and writes that may reach a
/// getter or setter). It is a thread-local cell rather than a host write
/// because a property read is the hottest op there is; the position moves into
/// the frame's [`Frame::pos`] only when that frame stops being the innermost,
/// and is cleared then, so it always describes the innermost frame.
pub fn set_op_pos(pos: u32) {
    if pos != 0 {
        OP_POS.with(|p| p.set(pos));
    }
}

/// The innermost frame is gone (popped, or swapped out with its generator):
/// what was pending for it describes no frame that remains.
fn clear_op_pos() {
    OP_POS.with(|p| p.set(0));
}

/// Where a script's text came from, as node names it in a source arrow and a
/// stack frame: the absolute path of a CommonJS file, the `file://` URL of an
/// ES module, `[eval]` / `[stdin]` for source given on the command line.
#[derive(Clone, Debug)]
pub struct ScriptOrigin {
    pub name: String,
    /// Lines the loader put in front of the user's text (the CommonJS
    /// wrapper's opening line), subtracted from every reported line.
    pub line_shift: u32,
    /// The runtime's own JavaScript (the ES module loader and the other JS
    /// factories): node shows its internals as `node:internal/…` frames that do
    /// not exist here, so this code's frames are left out of a stack and a
    /// source arrow never points into it.
    pub internal: bool,
}

impl ScriptOrigin {
    pub fn named(name: impl Into<String>) -> ScriptOrigin {
        ScriptOrigin {
            name: name.into(),
            line_shift: 0,
            internal: false,
        }
    }

    pub fn internal(name: impl Into<String>) -> ScriptOrigin {
        ScriptOrigin {
            internal: true,
            ..ScriptOrigin::named(name)
        }
    }
}

/// One script's range of the source address space: positions
/// `base ..= base + len` belong to `scripts[script]`.
pub struct ScriptRange {
    pub base: u32,
    pub len: u32,
    pub script: u32,
    pub origin: ScriptOrigin,
    /// Byte offset of every line start, computed on the first lookup.
    line_starts: std::cell::OnceCell<Vec<u32>>,
}

/// A source position resolved to node's terms.
pub struct SourceLocation<'a> {
    pub name: &'a str,
    /// 1-based, as node prints them; the column counts UTF-16 units, as V8's.
    pub line: u32,
    pub col: u32,
    /// The text of that line, without its terminator.
    pub source_line: &'a str,
    /// See [`ScriptOrigin::internal`].
    pub internal: bool,
}

/// The raise an in-flight exception came from: its error string, the source
/// position of the op that raised it, the frame depth it was raised at, and —
/// for an error the runtime raised rather than a JS `throw` — the stack frames
/// live at that moment, which are gone by the time a `catch` (or the fatal
/// report) builds the error object.
///
/// A raise propagates outward through every enclosing chunk, each of which
/// re-reports the same string. A report of the same string at the same or a
/// shallower depth is that propagation and keeps the original site; a
/// `catch` clears it, so the next raise of an equal string is recorded anew.
#[derive(Clone, Debug)]
pub struct ThrowSite {
    pub msg: String,
    pub pos: u32,
    /// One past the last position the report's caret underlines, for a
    /// SyntaxError, whose range is its offending token (empty at the end of
    /// the input); 0 for V8's one-character raise range.
    pub end: u32,
    pub depth: usize,
    pub frames: Option<String>,
}

/// A compiled `try`/`catch`/`finally` block. Bodies are bare chunks run in the
/// current scope.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct TryDef {
    pub block: Chunk,
    /// `(catch_param_name, catch_body)`.
    pub handler: Option<(Option<String>, Chunk)>,
    pub finalizer: Option<Chunk>,
}

/// A live closure value.
#[derive(Clone)]
pub struct FuncVal {
    pub def_id: usize,
    /// Captured lexical environment (enclosing scope chain), for free vars.
    pub env: Option<Env>,
    /// `this` captured at definition time (arrow functions).
    pub this: Option<Value>,
    pub is_arrow: bool,
    /// The owning class of a method or constructor (drives `super` resolution),
    /// by value: two classes may share a name, or have none. `None` for plain
    /// functions.
    pub home_class: Option<Value>,
    /// Whether that method is a STATIC one. `super.x` resolves against a
    /// different object in each case — the parent constructor for a static
    /// method, the parent's prototype for an instance method — and the class
    /// alone cannot tell them apart, since both carry the same one.
    pub home_static: bool,
    /// The object literal a shorthand method was defined in, for `super` inside
    /// it. A class method resolves `super` through `home_class` instead; this
    /// is the `[[HomeObject]]` an ordinary `{ m() { super.x } }` needs, and
    /// without it there was nothing to resolve against.
    pub home_object: Option<Value>,
    /// `new.target` captured at definition (arrow functions): an arrow has none
    /// of its own, so `new.target` and a `super()` call inside it use the
    /// enclosing constructor's.
    pub new_target: Option<Value>,
}

/// What an array iterator yields at each index: `keys()`, `values()` (and
/// `Symbol.iterator`), or `entries()`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ArrayIterKind {
    Keys,
    Values,
    Entries,
}

/// A heap object.
#[derive(Clone)]
pub enum JsObj {
    Str(String),
    Array(Vec<Value>),
    Object(IndexMap<String, Value>),
    Func(FuncVal),
    /// A first-class reference to a builtin function or namespace
    /// (`console.log`, `Math`, `parseInt`).
    Builtin(String),
    /// A bound method value (`obj.method` captured then called): dispatches
    /// through `call_method(recv, name, args)` when invoked.
    BoundMethod {
        recv: Value,
        name: String,
    },
    /// The single canonical `null`.
    Null,
    /// An iterator over a sequence, with a cursor.
    ///
    /// `items` is a snapshot, taken when the iterator was made. An ARRAY
    /// iterator is not one: `array` names the array and what each step yields,
    /// and every step reads the array as it is then (23.1.5.1), so a `for-of`
    /// sees an element pushed or written during the loop and stops at a length
    /// that shrank. `items` is empty for those.
    ///
    /// `brand` names the built-in iterator prototype a snapshot stands for —
    /// `"String Iterator"`, `"URLSearchParams Iterator"`, … — which is its
    /// `Symbol.toStringTag` and its `util.inspect` prefix. `None` is an
    /// iterator the runtime makes for its own iteration and never hands out.
    /// An array iterator is always `"Array Iterator"`, whatever this says.
    Iter {
        items: Vec<Value>,
        idx: usize,
        array: Option<(Value, ArrayIterKind)>,
        brand: Option<&'static str>,
    },
    /// A bound function (`fn.bind(thisArg, ...preargs)`).
    BoundFunc {
        target: Value,
        this: Value,
        args: Vec<Value>,
    },
    /// A class constructor value: the runtime object produced by a `class`.
    Class(ClassVal),
    /// A `Symbol` — a unique property key. `registered` marks a `Symbol.for`
    /// key (shared) vs a fresh `Symbol()`.
    Symbol {
        desc: Option<String>,
        id: u64,
    },
    /// A `Map` (or `WeakMap` when `weak`): insertion-ordered key→value entries.
    Map {
        entries: IndexMap<MapKey, (Value, Value)>,
        weak: bool,
    },
    /// A `Set` (or `WeakSet` when `weak`): insertion-ordered unique values.
    Set {
        entries: IndexMap<MapKey, Value>,
        weak: bool,
    },
    /// A live generator, backed by a stackful `corosensei` coroutine in
    /// `JsHost.generators`.
    Generator {
        id: u32,
    },
    /// A Promise, backed by a `PromiseCell` in `JsHost.promises`.
    Promise {
        id: u32,
    },
    /// An arbitrary-precision `BigInt` (`typeof === "bigint"`).
    BigInt(num_bigint::BigInt),
    /// A compiled regular expression (`/pat/flags` or `new RegExp(...)`).
    RegExp(Box<RegExpObj>),
    /// A `Proxy`: every essential internal method is diverted to `handler`'s
    /// traps (see `crate::proxy`). `revoked` is set by the thunk
    /// `Proxy.revocable` hands back, after which every operation throws.
    Proxy {
        target: Value,
        handler: Value,
        revoked: bool,
    },
}

/// Which variant a heap object is, carrying none of its contents.
///
/// Property access has to pick a branch by variant, but the code inside a branch
/// re-enters the host (`bound_method`, `lookup_chain`, `invoke`), so it cannot
/// hold a `&JsObj` borrow across the match. The way out used to be
/// `h.get(v).cloned()` — which deep-copies the entire backing store (a whole
/// `Vec<Value>`, `IndexMap`, or `String`) just to read its tag. That made one
/// property read O(len) and any loop over a collection O(n^2). This type is the
/// same discriminant with nothing attached, so the probe is O(1) and each branch
/// re-borrows for only the one field it actually needs.
/// The well-known symbols node-js actually honors. `Symbol.<name>` is the
/// interned symbol `@@Symbol.<name>`, and using it as a property key stores
/// under the sentinel string `@@<name>` (`property_key`) so the internal
/// lookups (`@@iterator`, `@@toPrimitive`, …) can find it without a symbol
/// table walk. Symbols V8 defines but node-js does not act on are deliberately
/// absent: a symbol that reads back while the operator it names ignores it would
/// be a silent fake. `hasInstance` is listed because `instance_of` consults it.
pub const WELL_KNOWN_SYMBOLS: &[&str] = &[
    "iterator",
    "asyncIterator",
    "toPrimitive",
    "toStringTag",
    "hasInstance",
    // Nine more the table was missing entirely, so `Symbol.species` and friends
    // read `undefined` and no protocol keyed on them could be expressed.
    "species",
    "isConcatSpreadable",
    "match",
    "matchAll",
    "replace",
    "search",
    "split",
    "unscopables",
    "dispose",
    "asyncDispose",
];

/// Whether the internal key `k` came from a SYMBOL used as a property key
/// (`@@sym:<id>`, or a well-known `@@iterator`), as opposed to one of node-js's
/// hidden slots (`@@native`, `@@bytes`, `@@ms`, `@@kind`, …). Only the former
/// is an observable JavaScript property.
pub fn is_symbol_key(k: &str) -> bool {
    match k.strip_prefix("@@") {
        Some(rest) => rest
            .strip_prefix("sym:")
            .map(|i| i.parse::<u64>().is_ok())
            .unwrap_or_else(|| WELL_KNOWN_SYMBOLS.contains(&rest)),
        None => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObjKind {
    Str,
    Array,
    Object,
    Func,
    Builtin,
    BoundMethod,
    Null,
    Iter,
    BoundFunc,
    Class,
    Symbol,
    Map,
    Set,
    Generator,
    Promise,
    BigInt,
    RegExp,
    Proxy,
}

impl JsObj {
    /// This object's variant, without touching its contents.
    pub fn kind(&self) -> ObjKind {
        match self {
            JsObj::Str(_) => ObjKind::Str,
            JsObj::Array(_) => ObjKind::Array,
            JsObj::Object(_) => ObjKind::Object,
            JsObj::Func(_) => ObjKind::Func,
            JsObj::Builtin(_) => ObjKind::Builtin,
            JsObj::BoundMethod { .. } => ObjKind::BoundMethod,
            JsObj::Null => ObjKind::Null,
            JsObj::Iter { .. } => ObjKind::Iter,
            JsObj::BoundFunc { .. } => ObjKind::BoundFunc,
            JsObj::Class(_) => ObjKind::Class,
            JsObj::Symbol { .. } => ObjKind::Symbol,
            JsObj::Map { .. } => ObjKind::Map,
            JsObj::Set { .. } => ObjKind::Set,
            JsObj::Generator { .. } => ObjKind::Generator,
            JsObj::Promise { .. } => ObjKind::Promise,
            JsObj::BigInt(_) => ObjKind::BigInt,
            JsObj::RegExp(_) => ObjKind::RegExp,
            JsObj::Proxy { .. } => ObjKind::Proxy,
        }
    }
}

/// A `RegExp` object: the compiled `fancy_regex::Regex` plus the JS-visible
/// source, flag booleans, and the mutable `lastIndex` cursor (used by `g`/`y`
/// matching). fancy-regex adds lookaround + backreferences on top of the Rust
/// `regex` fast path, so the JS grammar node-js can accept is a near-superset.
#[derive(Clone)]
pub struct RegExpObj {
    /// The translated regex. Construction of a pattern fancy-regex still cannot
    /// express (documented in BUGS.md) throws at `RegExp` build time, so a live
    /// `RegExpObj` always holds a compiled engine.
    ///
    /// Shared (`Rc`) rather than owned, because a regex LITERAL builds a fresh
    /// `RegExpObj` on every evaluation — it has to, since `lastIndex` is
    /// per-object mutable state — while the compiled engine behind it is
    /// immutable and identical every time. See `regexp::compiled`.
    pub re: std::rc::Rc<crate::regexp::Engine>,
    pub source: String,
    pub flags: String,
    pub global: bool,
    pub ignore_case: bool,
    pub multiline: bool,
    pub dot_all: bool,
    pub sticky: bool,
    pub unicode: bool,
    /// `lastIndex`, in UTF-16 code units; advanced by `exec`/`test` under the
    /// `g`/`y` flags. The newtype keeps it from being confused with the regex
    /// engine's byte offsets, which are the same shape and differ off the BMP.
    pub last_index: crate::utf16::U16Index,
}

/// A Promise's settled state and pending reactions.
pub struct PromiseCell {
    pub state: PromiseState,
    pub value: Value,
    /// Reactions registered while still pending; drained (as microtasks) on
    /// settle.
    pub reactions: Vec<PromiseReaction>,
    /// True once a rejection has been observed by a handler (`.then`/`.catch`),
    /// so the loop doesn't report it as unhandled.
    pub handled: bool,
    /// For the result promise of an async body: the source position of the
    /// `await` it is suspended in (0 when running, done, or not an async
    /// body). What node's unsettled top-level `await` warning points at.
    pub await_pos: u32,
}

/// A pending Promise reaction: a user `.then` (JS handlers + a result promise) or
/// a native continuation (Promise chaining / async `await` resumption).
pub enum PromiseReaction {
    Js {
        on_ful: Value,
        on_rej: Value,
        result: Value,
        /// The async context frame `.then` was called in; the handler runs in it.
        frame: AsyncFrame,
    },
    Native(Box<dyn FnOnce(PromiseState, Value) -> Result<(), String>>),
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum PromiseState {
    #[default]
    Pending,
    Fulfilled,
    Rejected,
}

/// A live class constructor. The prototype object (holding instance methods) and
/// the static-side own properties live on the heap; `parent` is the superclass
/// constructor value (`None` for a base class).
#[derive(Clone)]
pub struct ClassVal {
    pub name: String,
    /// The constructor function value (a `JsObj::Func`), or `None` for a class
    /// with only a synthesized default constructor.
    pub ctor: Option<Value>,
    pub parent: Option<Value>,
    /// `C.prototype` — the object instances delegate to.
    pub proto: Value,
    /// Static own properties (static methods/fields), plus `name`/`prototype`.
    pub statics: IndexMap<String, Value>,
    /// Instance field initializers: `(name, thunk_fn, name_anon_init)`, run
    /// per-instance after `super()` (or at construction start for a base class).
    /// `name_anon_init` records the SYNTACTIC fact that the initializer was an
    /// anonymous function definition, so 15.7.10 NamedEvaluation applies to its
    /// result — it cannot be re-derived at run time (a field initialised from an
    /// already-anonymous function held elsewhere must not be renamed).
    pub fields: Vec<(FieldKey, Value, bool)>,
    /// The private methods and accessors every instance receives before its
    /// fields are initialized.
    pub private_methods: Vec<(PrivateId, PrivateElement)>,
    /// The FuncDef holding the class's source span (`String(C)`).
    pub source_def: Option<usize>,
}

/// The identity of a declared private name.
pub type PrivateId = u32;

/// A private name (15.7.14). Each evaluation of a class body declares its own,
/// so a subclass reusing a name, or a second class made by the same factory,
/// never reaches the other's element.
pub struct PrivateName {
    /// The source spelling, `#` included.
    pub text: String,
    /// The declaring class's own name, which a failed brand check reports.
    pub class: String,
    pub brand: i64,
}

/// What a private name was declared as, carried by `ops::PRIVATE_NAME`: V8 words
/// a failed brand check differently for each.
pub mod brand {
    pub const FIELD: i64 = 0;
    /// An instance method or accessor.
    pub const METHOD: i64 = 1;
    /// A static method or accessor.
    pub const STATIC_METHOD: i64 = 2;
}

/// A private element (6.2.10).
#[derive(Clone)]
pub enum PrivateElement {
    Field(Value),
    Method(Value),
    Accessor {
        get: Option<Value>,
        set: Option<Value>,
    },
}

/// The name a class field is defined under.
#[derive(Clone)]
pub enum FieldKey {
    Public(String),
    Private(PrivateId),
}

/// The result of resolving `super.name`: a getter to invoke (accessor property)
/// or a directly-usable value (method / data property).
pub enum SuperRef {
    Getter(Value),
    Data(Value),
}

/// How a `yield*` was resumed when it was not by an ordinary `.next(x)`: the
/// completion a `.return(v)` or `.throw(e)` forced onto the suspended generator,
/// which 15.5.5 hands to the DELEGATE rather than raising at the `yield*`.
pub enum DelegateResume {
    Return(Value),
    Throw(Value),
}

/// A `Map`/`Set` key under SameValueZero: `NaN` collapses to one key, `-0` and
/// `+0` are the same key, primitives compare by value, objects by heap identity.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum MapKey {
    Undef,
    Null,
    Bool(bool),
    /// f64 bit pattern with `NaN` canonicalized and `-0` normalized to `+0`.
    Num(u64),
    /// A `BigInt` key, by its decimal string (SameValueZero: `1n` is one key).
    Big(String),
    Str(String),
    /// Heap identity (objects, arrays, functions, symbols).
    Ref(u32),
    /// A builtin intrinsic, by the name it answers to. Every bare reference
    /// to `Math` or `parseInt` allocates a fresh handle, so heap identity
    /// would make `new Set([Math, Math])` two entries; `strict_eq` compares
    /// these by name too.
    Intrinsic(String),
}

// ── environments ─────────────────────────────────────────────────────────────

/// The map behind a scope. Hashing these with `FxHash` instead of the default
/// was measured SLOWER, not faster — fib went 652ms to 1086ms and a 5M-iteration
/// counting loop 1894ms to 2381ms on the same machine — so the default stands.
pub type VarMap = IndexMap<String, Value>;

/// A local-variable environment, shared (by `Rc`) between a frame and any nested
/// function that captures it.
pub struct EnvData {
    pub vars: VarMap,
    /// The names in `vars` that were declared `const`, so an assignment to one
    /// throws (16.1.3 / 8.5.2 — an immutable binding rejects SetMutableBinding).
    ///
    /// A separate set rather than a flag inside `VarMap`'s value, because
    /// `set_name` is a hot path — the common case is an env with NO consts,
    /// where `is_empty()` settles it without hashing the name a second time.
    pub consts: rustc_hash::FxHashSet<String>,
    pub parent: Option<Env>,
    /// Sloppy-mode mapped `arguments` for the activation this env holds the
    /// parameters of (10.4.4). `None` for every other scope, which keeps the
    /// per-write check in `set_name` to one pointer test.
    pub mapped: Option<Box<MappedArgs>>,
    /// The binding object of a `with` statement: this scope has no variables of
    /// its own, and a name is looked up on the object before the scopes beyond.
    pub with_obj: Option<Value>,
}

/// The aliasing between a sloppy function's `arguments` object and its
/// parameter bindings: while `names[i]` is non-empty, `arguments[i]` and that
/// parameter are two names for one slot. A write through either side shows on
/// the other until `delete arguments[i]` removes the link.
pub struct MappedArgs {
    pub arguments: Value,
    /// `names[i]` is the parameter `arguments[i]` aliases, or empty when index
    /// `i` is unmapped (past the passed arguments, a shadowed duplicate name,
    /// or deleted).
    pub names: Vec<String>,
}
pub type Env = Rc<RefCell<EnvData>>;

/// An accessor property: `(getter, setter)`, either optional.
pub type Accessor = (Option<Value>, Option<Value>);

/// Prefix of the hidden property-map entry that reserves an accessor's slot in
/// own-key insertion order (see `set_accessor`).
/// The built-in iterator prototypes `ensure_iterator_protos` installs: the
/// `native_protos` key (also the `@proto:<key>:next` thunk's class) and the
/// `@@toStringTag` each carries, which is also the brand an iterator of that
/// kind reports.
pub const ITERATOR_PROTOS: &[(&str, &str)] = &[
    ("ArrayIterator", "Array Iterator"),
    ("MapIterator", "Map Iterator"),
    ("SetIterator", "Set Iterator"),
    ("StringIterator", "String Iterator"),
    ("RegExpStringIterator", "RegExp String Iterator"),
];

pub const ORD_MARKER: &str = "@@ord:";

/// The three ECMAScript own-property attributes. `PropAttrs::default()` is the
/// all-true shape a plain `o.k = v` assignment produces, which is why only
/// deviations need storing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropAttrs {
    pub writable: bool,
    pub enumerable: bool,
    pub configurable: bool,
}

impl Default for PropAttrs {
    fn default() -> Self {
        PropAttrs {
            writable: true,
            enumerable: true,
            configurable: true,
        }
    }
}

impl PropAttrs {
    /// The attribute shape V8 gives an internal-but-inspectable slot such as
    /// `Error.prototype.message`, `err.stack` or a `Buffer`'s view metadata:
    /// readable and replaceable, but never enumerated.
    pub const HIDDEN: PropAttrs = PropAttrs {
        writable: true,
        enumerable: false,
        configurable: true,
    };
}

fn new_env(parent: Option<Env>) -> Env {
    Rc::new(RefCell::new(EnvData {
        vars: VarMap::default(),
        consts: rustc_hash::FxHashSet::default(),
        parent,
        mapped: None,
        with_obj: None,
    }))
}

/// A fresh empty scope chained under `parent`.
pub fn child_env(parent: Env) -> Env {
    new_env(Some(parent))
}

/// One function activation.
pub struct Frame {
    pub env: Env,
    /// The env this activation started in — the FUNCTION scope. `var` and hoisted
    /// function declarations bind here no matter how many block scopes are open.
    pub base_env: Env,
    pub this_obj: Option<Value>,
    /// `new.target` for this activation (the constructor when invoked via `new`).
    pub new_target: Option<Value>,
    /// The class value owning the running method (drives `super`); `None` outside
    /// a class method/constructor.
    pub home_class: Option<Value>,
    /// Whether the running method is a static one — see `FuncVal::home_static`.
    pub home_static: bool,
    /// The object literal owning the running method — see
    /// `FuncVal::home_object`.
    pub home_object: Option<Value>,
    /// Whether the code in this activation is strict. A write the object
    /// refuses is a silent no-op in sloppy mode and a `TypeError` here, so the
    /// ASSIGNMENT SITE decides — not the object being written to.
    pub strict: bool,
    /// Source line the frame is currently executing (updated by the DAP line hook
    /// under `--dap`; stays 0 on ordinary runs).
    pub line: u32,
    /// The source position (in the host's source address space, see
    /// [`JsHost::source_location`]) of the op this frame is executing, as of
    /// its last call out or raise: what its `at …(file:line:col)` stack line
    /// reports. Written by the call ops, `new` and the raise paths; `0` until
    /// the frame does one of those.
    pub pos: u32,
    /// Whether this is an arrow function's activation. Its `this_obj` is the
    /// lexical `this`, not a receiver, so its stack line has no `Type.` prefix.
    pub arrow: bool,
    /// The function name that owns this frame, for the DAP `stackTrace`; `None`
    /// for the module frame and anonymous activations.
    pub owner: Option<String>,
    /// True ONLY for the program's module frame. A generator/async body runs on a
    /// coroutine whose swapped-in context holds just ITS OWN frame, so the frame
    /// COUNT cannot tell "module scope" from "coroutine body scope" — without this
    /// flag every top-level `let`/`var` in such a body declared a GLOBAL, shared
    /// across concurrent activations of the same function.
    pub is_module: bool,
    /// Whether this activation's `this` is bound yet — see [`ThisState`].
    pub this_state: ThisState,
}

/// The `[[ThisBindingStatus]]` of a function environment (9.1.1.3), as far as it
/// is observable: only a DERIVED class constructor starts with `this`
/// uninitialized, and only `super()` binds it.
///
/// The instance is still allocated up front (`construct_class`), so the
/// state is what makes it unreachable until then: `this` before `super()`, a
/// second `super()`, and returning without one are each the error node raises
/// rather than a silent write to the pre-allocated object.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThisState {
    /// Every other activation: `this` is whatever was passed in.
    #[default]
    Plain,
    /// A derived constructor before `super()` has returned.
    Pending,
    /// A derived constructor after `super()`.
    Bound,
}

/// A non-local control signal. `Break`/`Continue` carry the optional loop label
/// and are only raised when the target loop lives in an ENCLOSING chunk (a
/// `break` inside a `try` block, which the host runs as its own chunk); a
/// same-chunk `break` is a plain compiler-resolved jump.
#[derive(Clone)]
pub enum Signal {
    Return(Value),
    Break(Option<String>),
    Continue(Option<String>),
}

/// The JavaScript runtime.
pub struct JsHost {
    heap: Vec<JsObj>,
    /// Function templates, indexed by def id.
    pub funcs: Vec<FuncDef>,
    /// Every script text a loaded program was parsed from; a `FuncDef`'s
    /// `script` indexes it and its `span` slices it.
    pub scripts: Vec<std::sync::Arc<str>>,
    /// While a generator or async body runs, the frames of every context that
    /// resumed one, outermost first: a body runs with only its own frame
    /// installed, and these are the callers a stack trace continues into.
    outer_frames: Vec<Vec<Frame>>,
    /// The scripts that own a range of the source address space, by ascending
    /// base — what a source position resolves against. See
    /// [`JsHost::register_source`].
    pub source_map: Vec<ScriptRange>,
    /// try/catch/finally block templates, indexed by try id.
    pub tries: Vec<TryDef>,
    /// Module-level (global) names.
    globals: VarMap,
    /// The one uninitialized-binding marker, allocated on first use. See
    /// [`JsHost::tdz_marker`].
    tdz: Option<Value>,
    /// Module-top-level names still in their temporal dead zone. Kept out of
    /// `globals` so the marker is never reachable as `globalThis.<name>`.
    tdz_globals: rustc_hash::FxHashSet<String>,
    /// The call environment behind each mapped `arguments` object, by heap
    /// index: the route a write to `arguments[i]` takes to reach its parameter.
    mapped_arg_envs: rustc_hash::FxHashMap<u32, Env>,
    /// Top-level `const` names (a module frame declares into `globals`), so an
    /// assignment to one throws the same way a block-scoped `const` does.
    global_consts: rustc_hash::FxHashSet<String>,
    /// Script-level `let`/`const`/`class` names. They share the globals map with
    /// the global object's own properties but are not properties of it (9.1.1.4:
    /// the declarative half of the global environment record).
    global_lexicals: rustc_hash::FxHashSet<String>,
    /// The frame stack (bottom = module).
    frames: Vec<Frame>,
    /// The program's top-level scope — the scope runtime-compiled source runs in
    /// (`new Function`, indirect `eval`, `vm.runInThisContext`; see
    /// `run_chunk_in_global_scope`), as opposed to whatever function frame
    /// happens to be executing when that source is compiled.
    ///
    /// Held as its own field rather than read off `frames[0]` because a coroutine
    /// body runs with `frames` SWAPPED for its own one-frame context
    /// (`install_gen_ctx`), so the bottom frame is not the top-level frame there.
    ///
    /// Note this is node-js's ONE top-level scope. Node distinguishes the global
    /// scope from a CommonJS module's scope (a module body is a wrapper
    /// function), so in Node a file's top-level `var` is invisible to dynamic
    /// code; here the entry file is evaluated with Script semantics, so it stays
    /// visible. That is the same entry-file-is-a-Script divergence `BUGS.md`
    /// records for top-level `return`, not a separate one — and `node -e`, which
    /// really is a Script, matches Node exactly.
    global_env: Env,
    pub error: Option<String>,
    /// The in-flight thrown value, if any (JS `throw`).
    pub exc: Option<Value>,
    /// Where the in-flight exception was raised — see [`ThrowSite`].
    pub throw_site: Option<ThrowSite>,
    /// Whether the exception that is about to end the process is an unhandled
    /// promise rejection, whose source arrow node takes from where the error
    /// was CREATED rather than from where it was thrown.
    pub fatal_from_promise: bool,
    /// Whether the module frame (frame 0) no longer runs the program's top
    /// level: once that has returned, or when the entry is an ES module (whose
    /// body runs in a function of its own). A stack then leaves the frame out.
    pub module_frame_done: bool,
    /// The current async context frame (see [`Task`]).
    pub async_frame: AsyncFrame,
    pub signal: Option<Signal>,
    /// A forced `.return(v)` / `.throw(e)` that arrived at a `yield*`, waiting
    /// for the delegate step that applies it to the delegate (see
    /// `DelegateResume`).
    pub delegate_resume: Option<DelegateResume>,
    /// Nesting count of [`JsHost::with_forced_strict`].
    forced_strict: u32,
    /// Promises that settled REJECTED this tick. Drained at each microtask
    /// checkpoint: any still without a handler is an unhandled rejection.
    pub pending_rejections: Vec<u32>,
    /// `process.on(event, fn)` listeners, by event name.
    pub process_listeners: IndexMap<String, Vec<ProcListener>>,
    /// The canonical `null` handle (allocated once).
    null_val: Value,
    /// `[[Prototype]]` link per heap object, by heap index. Absent = default
    /// (`Object.prototype` for objects, `null` for the root).
    protos: HashMap<u32, Value>,
    /// Heap objects whose `[[Prototype]]` is *explicitly* null — via
    /// `Object.create(null)` or `Object.setPrototypeOf(o, null)`. Distinct from a
    /// bare `{}` (absent from `protos` but conceptually `Object.prototype`), which
    /// is why `Object.create(null) instanceof Object` can read `false`.
    null_proto_objs: HashSet<u32>,
    /// Own properties of function objects (functions are objects in JS): a live
    /// closure's `name`/`prototype`/static-ish members. Keyed by heap index.
    fn_props: HashMap<u32, IndexMap<String, Value>>,
    /// Accessor (getter/setter) properties per owning object, by heap index then
    /// key: `(get, set)`. Class `get x()`/`set x()` install here on the prototype.
    accessors: HashMap<u32, IndexMap<String, Accessor>>,
    /// Own-property attributes that deviate from the plain-assignment default
    /// (`{writable, enumerable, configurable}` all true), by heap index then key.
    /// Only non-default entries are stored, so an ordinary object costs nothing;
    /// `prop_attrs` returns the default for any key absent here. This is what
    /// makes `Object.defineProperty(o, k, {enumerable: false})` invisible to
    /// `Object.keys`/`for-in`/`JSON.stringify` while `getOwnPropertyNames` still
    /// reports it, and what hides `Error`'s `message`/`stack` the way V8 does.
    prop_attrs: HashMap<u32, IndexMap<String, PropAttrs>>,
    /// Heap objects sealed against new properties by `Object.preventExtensions`,
    /// `Object.seal` or `Object.freeze`.
    non_extensible: HashSet<u32>,
    /// Every private name declared so far, indexed by [`PrivateId`].
    private_names: Vec<PrivateName>,
    /// The `[[PrivateElements]]` of every object, by heap index and name.
    private_elements: rustc_hash::FxHashMap<(u32, PrivateId), PrivateElement>,
    /// The ELIDED element positions of each array, by heap index. Absent (the
    /// overwhelmingly common case) means the array is dense.
    ///
    /// A hole is deliberately NOT a `Value` variant. A sentinel value would have
    /// to be mapped back to `undefined` at every element read in the runtime, and
    /// a single missed read would leak an un-nameable value into user code — a
    /// worse failure than storing `undefined` and losing the distinction. Keeping
    /// the marker OUTSIDE the value domain makes that leak structurally
    /// impossible: the element vector still holds a perfectly ordinary
    /// `Value::Undef` at a hole, so any code path that has not been taught about
    /// holes degrades to exactly the pre-existing behaviour (a visible
    /// `undefined`) instead of producing something unrepresentable.
    ///
    /// Sized like the array it describes in the worst case (`new Array(n)` marks
    /// every index), which is the same order as the `Vec<Value>` already paid for
    /// that array — so it cannot turn a working allocation into an OOM.
    array_holes: HashMap<u32, rustc_hash::FxHashSet<usize>>,
    /// See `take_super_replacement`.
    super_replacement: Option<Value>,
    /// `(parent, protoParent)` from the `CLASS_HERITAGE` check that runs just
    /// before `MKCLASS`: the `prototype` Get 15.7.14 step 8 performed, handed
    /// to `build_class` so it is not read (and a getter or proxy trap run) twice.
    pub heritage_proto: Option<(Value, Value)>,
    /// Set by `run_class_ctor` for the one call that follows: the next user
    /// function activation is a derived constructor and starts `Pending`.
    derived_ctor_next: bool,
    /// Whether the entry script's top-level `var`s bind to its own scope rather
    /// than to the globals map — the CommonJS wrapper Node puts every file in.
    module_scope: bool,
    /// User-assigned static properties on a builtin namespace/constructor, keyed
    /// by namespace name then property (`Error` → `prepareStackTrace`,
    /// `stackTraceLimit`). Each bare `Error` reference allocates a fresh
    /// `Builtin` handle, so these cannot live in `fn_props` (which is per-heap-
    /// index); this stable side table lets `Error.prepareStackTrace = fn` persist.
    builtin_statics: HashMap<String, IndexMap<String, Value>>,
    /// `lib/buffer.js`'s shared allocation pool, `(allocPool, poolSize,
    /// poolOffset)` — created on first use by `buffer::pooled`.
    pub buffer_pool: Option<(Value, usize, usize)>,
    /// The shared well-known `Object.prototype` object (chain root for objects).
    object_proto: Value,
    /// Class name of each class `prototype` object, by heap index — lets an
    /// instance recover its constructor name (for `util.inspect` prefix and
    /// `obj.constructor.name`).
    proto_class: HashMap<u32, Value>,
    /// Well-known prototype objects for the builtin error constructors, by name.
    error_protos: HashMap<String, Value>,
    /// The template object of each tagged-template SITE, keyed by the chunk that
    /// holds the site and the site's ordinal within its compilation.
    ///
    /// GetTemplateObject (13.2.8.4) caches by Parse Node, so a site evaluated
    /// twice hands back the SAME object: ``const t = () => tag`x`;`` makes
    /// `t() === t()` true, and a tag that memoizes on the strings array — the
    /// documented reason the object is cached, and how `lit-html` and `graphql`
    /// avoid re-parsing — saw a fresh array every call here. Two sites with
    /// identical text are still distinct objects, which the chunk hash plus the
    /// ordinal keep apart.
    template_objects: HashMap<(u64, u64), Value>,
    /// Real prototype *objects* for the builtin exotics whose instances need a
    /// genuine `[[Prototype]]` link (`Buffer`, `Uint8Array`). Most builtin
    /// prototypes are `Builtin("<Ctor>.prototype")` thunk namespaces, which
    /// cannot appear on a prototype chain and report `typeof "function"`.
    native_protos: HashMap<String, Value>,
    /// `Symbol.for` registry: description → symbol value.
    symbol_registry: HashMap<String, Value>,
    /// Monotonic id source for fresh `Symbol()` values.
    next_symbol: u64,
    /// Every live symbol by its id, so a `@@sym:<id>` property key can be
    /// turned back into the symbol VALUE for `Object.getOwnPropertySymbols`.
    symbols_by_id: HashMap<u64, Value>,
    /// Well-known symbol ids (`Symbol.iterator` …) to their ECMAScript name.
    /// Identity is by id, not description, so a user `Symbol("Symbol.iterator")`
    /// is a distinct key.
    well_known_ids: HashMap<u64, String>,
    /// Suspended generator coroutines, indexed by `JsObj::Generator.id`.
    generators: Vec<GenCell>,
    /// Promise cells, indexed by `JsObj::Promise.id`.
    promises: Vec<PromiseCell>,
    /// Whether the loop is part-way through draining the microtask queue, so a
    /// `nextTick` queued by one of them waits for the round to finish. See
    /// `next_microtask`.
    draining_micro: bool,
    /// `process.nextTick` callbacks (drained before promise microtasks).
    pub nextticks: std::collections::VecDeque<Task>,
    /// Promise-reaction / `queueMicrotask` microtasks.
    pub microtasks: std::collections::VecDeque<Task>,
    /// Completed asynchronous I/O whose callback is waiting for the loop's poll
    /// phase: an `fs` callback, a `child_process.exec` result, a `zlib` or
    /// `crypto` thread-pool job. In node these arrive from libuv as MACROTASKS,
    /// so every `nextTick` and promise job queued by the code that started the
    /// operation runs first. See `queue_io_callback`.
    io_completions: std::collections::VecDeque<Task>,
    /// `setTimeout`/`setInterval`/`setImmediate` macrotasks.
    pub macrotasks: Vec<Timer>,
    /// Monotonic timer-id source.
    next_timer: u64,
    /// The virtual clock (ms): the `vdeadline` of the latest timer fired.
    virtual_now: f64,
    /// Cloned by I/O worker threads to post `IoTask`s back to the main-thread
    /// event loop. Kept alive for the host's lifetime so the loop's `recv` never
    /// sees a spurious `Disconnected` while a server is running.
    io_tx: Sender<IoTask>,
    /// Owned by the event loop (taken out for the blocking `recv`). Receives the
    /// `IoTask`s posted by I/O threads.
    io_rx: Option<Receiver<IoTask>>,
    /// Ref-count of "things keeping the process alive": open listeners, live
    /// sockets, ref'd handles. The loop exits only when this is `0` AND both task
    /// queues are empty. A pure script never touches it, so it exits exactly as
    /// before.
    open_handles: usize,
    /// In-process output sink. When `Some`, everything the program writes to
    /// stdout/stderr is appended here instead of reaching the process streams —
    /// what an embedder (a TUI that owns the terminal) needs so a `console.log`
    /// cannot corrupt its display. `None` (the default) is the ordinary
    /// standalone `node` behaviour: writes go straight to the real streams.
    ///
    /// Bytes, not `String`: a program may legitimately write output that is not
    /// valid UTF-8 (`process.stdout.write(Buffer.from([0xff]))`), and a `String`
    /// buffer can only hold the lossy `U+FFFD` transcription of it.
    capture: Option<Vec<u8>>,
    /// Whether [`Self::capture`] also takes stderr writes: set by
    /// [`JsHost::begin_capture`] (a TUI keeps both streams off the terminal),
    /// cleared by [`JsHost::begin_stdout_capture`].
    capture_stderr: bool,
    /// Standard input an embedder supplied ([`JsHost::set_stdin`]); `None` reads
    /// the process stdin. Read through [`with_stdin_reader`].
    stdin: Option<std::io::Cursor<Vec<u8>>>,
    /// `process.exitCode`: the code the process exits with when the event loop
    /// drains, or `None` while unset. Separate from an explicit
    /// `process.exit(n)`, which exits immediately with `n`.
    pub exit_code: Option<i32>,
    /// An `uncaughtException` listener itself threw. Node treats that as fatal
    /// with status 7 and fires no `exit` event.
    pub fatal_handler_failed: bool,
    /// Whether the `exit` event has already been emitted, so the `process.exit`
    /// path and the end-of-loop path cannot both fire it (Node's `_exiting`).
    pub exiting: bool,
    /// The one `globalThis` object. It has to be a singleton: `globalThis` is an
    /// identity in JS, so `globalThis === globalThis` is `true` and a property
    /// written through one read is visible through the next. Minting a fresh
    /// object per read made both false.
    global_obj: Value,
}

/// One `process.on`/`process.once` registration. `once` is not decoration: a
/// `once` listener must be UNREGISTERED before it runs, so a second `emit` of
/// the same event does not reach it. Treating `once` as an alias of `on` made
/// `process.once('e', f); process.emit('e'); process.emit('e')` call `f` twice
/// and leave it in `process.listeners('e')` — node v26.7.0 calls it once and
/// reports zero listeners afterwards.
#[derive(Clone)]
pub struct ProcListener {
    pub f: Value,
    pub once: bool,
}

/// A queued unit of work: either a JS callback invocation (`queueMicrotask`,
/// `nextTick`, timer body) or a native step (Promise reaction / async resume).
///
/// Each carries the ASYNC CONTEXT FRAME current when it was queued and runs in
/// it — node's `AsyncContextFrame`, which is what an `AsyncLocalStorage`
/// store follows across `setTimeout`, `nextTick`, promise jobs and I/O
/// callbacks.
pub enum Task {
    Js {
        cb: Value,
        args: Vec<Value>,
        frame: AsyncFrame,
    },
    Native(Box<dyn FnOnce() -> Result<(), String>>, AsyncFrame),
}

impl Task {
    fn run(self) -> Result<(), String> {
        match self {
            Task::Js { cb, args, frame } => in_frame(frame, || invoke(&cb, args, None).map(|_| ())),
            Task::Native(f, frame) => in_frame(frame, f),
        }
    }
}

/// An async context frame: each `AsyncLocalStorage` (by heap index) with its
/// store. Immutable once built — a `run`/`enterWith` makes a new one — so a
/// queued task can hold the frame it was created in.
pub type AsyncFrame = std::rc::Rc<Vec<(u32, Value)>>;

/// Run `f` with `frame` as the current async context frame, restoring the
/// previous one afterwards (a store a callback `enterWith`s stays inside it).
pub fn in_frame<R>(frame: AsyncFrame, f: impl FnOnce() -> R) -> R {
    let prev = with_host(|h| std::mem::replace(&mut h.async_frame, frame));
    let r = f();
    with_host(|h| h.async_frame = prev);
    r
}

/// The current frame with `key`'s store set to `store` (or removed, for `None`).
pub fn frame_with(key: u32, store: Option<Value>) -> AsyncFrame {
    let cur = with_host(|h| h.async_frame.clone());
    let mut v: Vec<(u32, Value)> = cur.iter().filter(|(k, _)| *k != key).cloned().collect();
    if let Some(s) = store {
        v.push((key, s));
    }
    std::rc::Rc::new(v)
}

/// A scheduled macrotask (`setTimeout`/`setInterval`/`setImmediate`). Ordering
/// is by `(delay, seq)` — a deterministic virtual clock, never wall time.
pub struct Timer {
    pub id: u64,
    pub delay: f64,
    pub seq: u64,
    pub callback: Value,
    pub args: Vec<Value>,
    pub cancelled: bool,
    /// Repeat period in ms for a `setInterval` timer; `None` for the one-shot
    /// `setTimeout`/`setImmediate`. A repeating timer is re-armed with a fresh
    /// deadline each time it fires, so it keeps the loop alive indefinitely —
    /// exactly like Node, where `setInterval` runs until cleared.
    pub interval: Option<f64>,
    /// Node's `ref`/`unref` handle bit. Only a *referenced* pending timer keeps
    /// the event loop alive; an unref'd one still fires while the loop happens
    /// to be alive for another reason, but never holds it open by itself.
    pub refed: bool,
    /// Real wall-clock deadline (`now + delay`), used only on the real-clock
    /// path (an open handle or a pending interval). On the pure virtual clock
    /// this is ignored.
    pub deadline: Instant,
    /// The async context frame the timer was created in; its callback runs in it.
    pub frame: AsyncFrame,
    /// The virtual-clock deadline: the host's `virtual_now` when scheduled plus
    /// `delay`. The virtual clock fires timers in this order, so a 5 ms timer
    /// scheduled at virtual time 10 runs after a 12 ms one scheduled at 0;
    /// ordering by `delay` alone ran every short timer first, however late it
    /// was scheduled.
    pub vdeadline: f64,
}

/// One suspended generator. `coro` is `None` only while actively running (taken
/// out across `Coroutine::resume`); `ctx` holds its volatile execution context
/// (frames/signal/error/exc) while suspended.
struct GenCell {
    coro: Option<corosensei::Coroutine<Value, Value, Result<Value, String>>>,
    /// Raw pointer to the coroutine body's `Yielder`, published on entry (same
    /// thread → valid for the body's life). Read by `yield` to suspend.
    yielder: *const (),
    ctx: GenContext,
    done: bool,
    /// True once the body has been resumed at least once (so it is suspended at a
    /// `yield`). `.return()`/`.throw()` only unwind a *started* generator.
    started: bool,
    /// A completion injected by `.return(v)` / `.throw(e)`: consumed by the next
    /// `yield` resume so the body unwinds (running any pending `finally`).
    inject: Option<GenInject>,
    /// True for an `async function*` body, where `await` AND `yield` share one
    /// coroutine yielder: `await` wraps its operand in an await marker so the
    /// driver can tell an internal suspension from a real yield.
    async_gen: bool,
    /// `[[AsyncGeneratorQueue]]` — pending requests as
    /// `(completion, step promise id)`. ECMA-262 27.6.3.6 keeps this queue so
    /// overlapping requests resume the body ONE AT A TIME and settle in request
    /// order; without it a second request issued before the first settles races
    /// past it and the results arrive swapped. `.next`, `.return` AND `.throw`
    /// all enqueue — a `.return()` that skipped the queue would terminate the
    /// body while an earlier `.next()` was still suspended on an `await`, and
    /// that `.next()` would then wrongly report `{done: true}`.
    queue: std::collections::VecDeque<(GenReq, u32)>,
    /// True while a queued request is being driven.
    running: bool,
    /// The [`stack_floor`] that applies while this generator's body is running.
    ///
    /// A corosensei coroutine executes on its OWN mmap'd stack, so the address
    /// range the thread's pthread record describes says nothing about how much
    /// room the body has left. Recorded from the coroutine's `Stack::limit()` at
    /// construction and swapped in around every resume; without it the guard
    /// compared a coroutine stack pointer against the main stack's floor and
    /// (depending on where mmap landed) either fired immediately or never.
    stack_floor: usize,
}

/// A forced completion pushed into a suspended generator by `.return()`/`.throw()`.
enum GenInject {
    Return(Value),
    Throw(Value),
}

/// One queued `[[AsyncGeneratorQueue]]` request. ECMA-262 27.6.3.6
/// `AsyncGeneratorEnqueue` records a *completion*, not just a sent value, which
/// is why `.return()` and `.throw()` queue behind pending `.next()` calls
/// instead of unwinding the body on the spot.
#[derive(Clone)]
pub enum GenReq {
    /// `.next(v)` — resume normally with `v`.
    Next(Value),
    /// `.return(v)` — resume with a forced return completion.
    Return(Value),
    /// `.throw(e)` — resume with a forced throw completion.
    Throw(Value),
}

/// The mutable "execution registers" swapped at every generator resume/suspend
/// boundary so a suspended generator's half-finished frame/signal state never
/// leaks into the resuming caller. The heap, function/class tables and globals
/// are shared and never swapped.
#[derive(Default)]
struct GenContext {
    frames: Vec<Frame>,
    error: Option<String>,
    exc: Option<Value>,
    signal: Option<Signal>,
}

thread_local! {
    /// Id of the generator whose body is currently executing, or `None` at the
    /// root. `yield` suspends this generator.
    static CUR_GEN: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    static HOST: RefCell<JsHost> = RefCell::new(JsHost::new());
}

/// Run `f` with mutable access to the thread-local host.
pub fn with_host<R>(f: impl FnOnce(&mut JsHost) -> R) -> R {
    HOST.with(|h| f(&mut h.borrow_mut()))
}

/// Reset the host to a clean slate (fresh module frame).
/// Run `f` against the program's standard input: the buffer set by
/// [`JsHost::set_stdin`] when there is one, else the locked process stdin.
///
/// The buffer is taken out of the host for the duration of `f`, so `f` runs
/// with no host borrow held.
pub fn with_stdin_reader<T>(f: impl FnOnce(&mut dyn std::io::BufRead) -> T) -> T {
    let Some(mut buf) = with_host(|h| h.stdin.take()) else {
        return f(&mut std::io::stdin().lock());
    };
    let r = f(&mut buf);
    with_host(|h| h.stdin = Some(buf));
    r
}

pub fn reset_host() {
    with_host(|h| *h = JsHost::new());
    // Drop any cached module handles / factory closure — they index the old heap.
    crate::module::reset();
}

impl Default for JsHost {
    fn default() -> Self {
        Self::new()
    }
}

impl JsHost {
    pub fn new() -> JsHost {
        let global_env = new_env(None);
        let (io_tx, io_rx) = std::sync::mpsc::channel();
        let mut h = JsHost {
            tdz: None,
            tdz_globals: Default::default(),
            mapped_arg_envs: Default::default(),
            heap: Vec::new(),
            funcs: Vec::new(),
            scripts: Vec::new(),
            source_map: Vec::new(),
            outer_frames: Vec::new(),
            tries: Vec::new(),
            globals: VarMap::default(),
            global_consts: rustc_hash::FxHashSet::default(),
            global_lexicals: Default::default(),
            frames: vec![Frame {
                env: global_env.clone(),
                base_env: global_env.clone(),
                this_obj: None,
                new_target: None,
                home_class: None,
                home_static: false,
                home_object: None,
                strict: false,
                line: 0,
                pos: 0,
                arrow: false,
                owner: None,
                is_module: true,
                this_state: ThisState::Plain,
            }],
            global_env,
            error: None,
            exc: None,
            throw_site: None,
            fatal_from_promise: false,
            module_frame_done: false,
            async_frame: std::rc::Rc::new(Vec::new()),
            signal: None,
            pending_rejections: Vec::new(),
            process_listeners: IndexMap::new(),
            null_val: Value::Undef,
            protos: HashMap::new(),
            null_proto_objs: HashSet::new(),
            fn_props: HashMap::new(),
            accessors: HashMap::new(),
            prop_attrs: HashMap::new(),
            non_extensible: HashSet::new(),
            private_names: Vec::new(),
            private_elements: rustc_hash::FxHashMap::default(),
            array_holes: HashMap::new(),
            super_replacement: None,
            derived_ctor_next: false,
            heritage_proto: None,
            delegate_resume: None,
            forced_strict: 0,
            module_scope: false,
            builtin_statics: HashMap::new(),
            buffer_pool: None,
            object_proto: Value::Undef,
            proto_class: HashMap::new(),
            error_protos: HashMap::new(),
            template_objects: HashMap::new(),
            native_protos: HashMap::new(),
            symbol_registry: HashMap::new(),
            next_symbol: 1,
            symbols_by_id: HashMap::new(),
            well_known_ids: HashMap::new(),
            generators: Vec::new(),
            promises: Vec::new(),
            microtasks: std::collections::VecDeque::new(),
            draining_micro: false,
            io_completions: std::collections::VecDeque::new(),
            nextticks: std::collections::VecDeque::new(),
            macrotasks: Vec::new(),
            next_timer: 1,
            virtual_now: 0.0,
            io_tx,
            io_rx: Some(io_rx),
            open_handles: 0,
            capture: None,
            capture_stderr: false,
            stdin: None,
            exit_code: None,
            fatal_handler_failed: false,
            exiting: false,
            global_obj: Value::Undef,
        };
        h.null_val = h.alloc(JsObj::Null);
        // `Object.prototype`: the chain root, its own `[[Prototype]]` is null.
        h.object_proto = h.new_object(IndexMap::new());
        h.global_obj = h.new_object(IndexMap::new());
        h
    }

    /// Whether `v` IS the one `globalThis` object (not merely an object).
    pub fn is_global_object(&self, v: &Value) -> bool {
        !matches!(self.global_obj, Value::Undef) && self.global_obj == *v
    }

    /// The `globalThis` object — one per host, so its identity and its
    /// properties both survive across reads.
    pub fn global_object(&mut self) -> Value {
        if matches!(self.global_obj, Value::Undef) {
            self.global_obj = self.new_object(IndexMap::new());
        }
        self.global_obj.clone()
    }

    // ── prototype chain ──────────────────────────────────────────────────
    /// The `[[Prototype]]` of a heap value, if explicitly linked.
    pub fn proto_of(&self, v: &Value) -> Option<Value> {
        if let Value::Obj(i) = v {
            self.protos.get(i).cloned()
        } else {
            None
        }
    }
    /// Set `v`'s `[[Prototype]]` to `proto`. Null links the object as an explicit
    /// null-prototype object (recorded so `instanceof Object` reads false);
    /// undefined just clears any link without the null marker.
    pub fn set_proto(&mut self, v: &Value, proto: Value) {
        if let Value::Obj(i) = v {
            if self.is_null(&proto) {
                self.protos.remove(i);
                self.null_proto_objs.insert(*i);
            } else if matches!(proto, Value::Undef) {
                self.protos.remove(i);
            } else {
                self.protos.insert(*i, proto);
                self.null_proto_objs.remove(i);
            }
        }
    }
    /// Whether `v`'s `[[Prototype]]` was explicitly set to null.
    pub fn has_null_proto(&self, v: &Value) -> bool {
        matches!(v, Value::Obj(i) if self.null_proto_objs.contains(i))
    }
    /// Whether `util.inspect` renders `v` with the `[Object: null prototype]`
    /// tag. That is a question about the object's ACTUAL `[[Prototype]]`, which
    /// for `Object.prototype` is null even though nothing ever set it so: it is
    /// the chain root and was never passed through `set_proto`, so the
    /// explicitly-nulled registry does not hold it and `console.log(Object
    /// .prototype)` printed a bare `{}` where node prints the tag.
    ///
    /// Kept apart from [`Self::has_null_proto`], which nine other call sites ask
    /// about whether Object.prototype's own methods and `__proto__` accessor are
    /// INHERITED. `Object.prototype` inherits nothing and still owns all of them.
    pub fn inspects_null_proto(&self, v: &Value) -> bool {
        self.has_null_proto(v) || *v == self.object_proto
    }
    pub fn object_proto(&self) -> Value {
        self.object_proto.clone()
    }
    /// Record that the prototype object `proto` belongs to the class constructor
    /// `class_val` (so instances can recover their constructor).
    pub fn tag_proto_class(&mut self, proto: &Value, class_val: Value) {
        if let Value::Obj(i) = proto {
            self.proto_class.insert(*i, class_val);
        }
    }
    /// The class whose `prototype` object IS `v`, if `v` is one.
    pub fn class_owning_proto(&self, v: &Value) -> Option<Value> {
        match v {
            Value::Obj(i) => self.proto_class.get(i).cloned(),
            _ => None,
        }
    }
    /// The class constructor value nearest in `obj`'s prototype chain, if any.
    pub fn class_of(&self, obj: &Value) -> Option<Value> {
        let mut cur = self.proto_of(obj);
        while let Some(p) = cur {
            if let Value::Obj(i) = &p {
                if let Some(c) = self.proto_class.get(i) {
                    return Some(c.clone());
                }
            }
            cur = self.proto_of(&p);
        }
        None
    }
    /// The constructor display name of `obj` for `util.inspect` (empty ⇒ plain
    /// object, no prefix).
    pub fn ctor_name(&self, obj: &Value) -> String {
        if let Some(c) = self.class_of(obj) {
            // `callable_name`, not the class record's own name: an anonymous
            // class expression is named by inference from its binding
            // (`const X = class {}`), which lands as an own `name` property,
            // and node prints `new X()` as `X {}`.
            if let Some(JsObj::Class(_)) = self.get(&c) {
                return self.callable_name(&c);
            }
        }
        // A `function F(){}` constructor is not a `class`, so it has no
        // `proto_class` entry. V8's `getConstructorName` walks the prototype
        // chain for an own `constructor` that is a named function — which is
        // what makes `console.log(new F())` print `F { y: 2 }`.
        let mut cur = self.proto_of(obj);
        while let Some(p) = cur {
            let ctor = match self.get(&p) {
                Some(JsObj::Object(props)) => props.get("constructor").cloned(),
                Some(JsObj::Func(_)) | Some(JsObj::Class(_)) => self.fn_prop(&p, "constructor"),
                _ => None,
            };
            if let Some(f) = ctor {
                let n = self.callable_name(&f);
                if !n.is_empty() {
                    return n;
                }
            }
            cur = self.proto_of(&p);
        }
        String::new()
    }

    /// The prefix node's `getPrefix` gives a builtin collection: `Map(2) ` for
    /// a plain one, `M2(2) [Map] ` for an instance of a subclass (constructor
    /// name, then the builtin tag in brackets). `size` is `None` for a kind
    /// with no count (`Promise`).
    fn builtin_prefix(&self, v: &Value, tag: &str, size: Option<usize>) -> String {
        let ctor = self.ctor_name(v);
        let count = size.map(|n| format!("({n})")).unwrap_or_default();
        if ctor.is_empty() || ctor == tag {
            format!("{tag}{count} ")
        } else {
            format!("{ctor}{count} [{tag}] ")
        }
    }

    /// The `[Name]` stub a builtin collection collapses to past the depth
    /// limit: `[Map]`, or `[M2 [Map]]` for a subclass instance.
    fn builtin_depth_stub(&self, v: &Value, tag: &str) -> String {
        let ctor = self.ctor_name(v);
        if ctor.is_empty() || ctor == tag {
            format!("[{tag}]")
        } else {
            format!("[{ctor} [{tag}]]")
        }
    }

    /// Whether a callable owns a `prototype` property. `MakeConstructor`
    /// (10.2.5) runs for an ordinary function definition and for every
    /// generator; an arrow, a `MethodDefinition`, an async function and a bound
    /// function are not constructors and own none.
    /// `Some("Generator")` / `Some("AsyncGenerator")` for a `function*` /
    /// `async function*`, naming the intrinsic its objects inherit from.
    pub fn generator_kind(&self, v: &Value) -> Option<&'static str> {
        match self.get(v) {
            Some(JsObj::Func(f)) => match self.funcs.get(f.def_id) {
                Some(d) if d.is_generator && d.is_async => Some("AsyncGenerator"),
                Some(d) if d.is_generator => Some("Generator"),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn owns_prototype(&self, v: &Value) -> bool {
        match self.get(v) {
            Some(JsObj::Class(_)) => true,
            Some(JsObj::Func(f)) => match self.funcs.get(f.def_id) {
                Some(d) => d.is_generator || !(d.is_arrow || d.is_async || d.is_method),
                None => false,
            },
            _ => false,
        }
    }

    /// A function's own-property table (created on demand).
    pub fn fn_prop(&self, v: &Value, name: &str) -> Option<Value> {
        if let Value::Obj(i) = v {
            self.fn_props.get(i).and_then(|m| m.get(name).cloned())
        } else {
            None
        }
    }

    /// A class static member, inherited down the constructor chain: a subclass
    /// sees its superclass's `static` methods/fields (`Sub.create` → `Base.create`).
    pub fn class_static(&self, class_val: &Value, name: &str) -> Option<Value> {
        let mut cur = class_val.clone();
        loop {
            if let Some(v) = self.fn_prop(&cur, name) {
                return Some(v);
            }
            match self.get(&cur) {
                Some(JsObj::Class(_)) => cur = self.class_ctor_parent(&cur)?,
                _ => return None,
            }
        }
    }

    /// The first `extends` ancestor that is NOT a user class — the builtin
    /// constructor a class chain bottoms out in (`class D extends Array {}` →
    /// the `Array` builtin), or `None` for a chain of user classes only.
    ///
    /// `class_static` walks `ClassVal.parent` and gives up the moment the parent
    /// stops being a `Class`, so a static declared by the BUILTIN half of the
    /// chain was unreachable: `D.from` read `undefined` where node inherits
    /// `Array.from`. Returning the ancestor lets the caller finish the lookup
    /// with an ordinary property read, which is what reaches a builtin's
    /// statics.
    pub fn class_builtin_ancestor(&self, class_val: &Value) -> Option<Value> {
        let mut cur = class_val.clone();
        loop {
            match self.get(&cur) {
                Some(JsObj::Class(_)) => cur = self.class_ctor_parent(&cur)?,
                _ => return Some(cur),
            }
        }
    }
    pub fn set_fn_prop(&mut self, v: &Value, name: &str, val: Value) {
        if let Value::Obj(i) = v {
            self.fn_props
                .entry(*i)
                .or_default()
                .insert(name.to_string(), val);
        }
        // `name` and `prototype` are own properties of every function/class, but
        // never enumerable ones (SetFunctionName 10.2.9, MakeConstructor
        // 10.2.5), so `Object.keys(fn)` and `for (k in fn)` report only what a
        // script assigned. An ARRAY receiver reaching the same side table has no
        // such exotic keys — `arr.name = 'x'` is an ordinary enumerable property.
        if !matches!(
            self.kind_of(v),
            Some(ObjKind::Func) | Some(ObjKind::Class) | Some(ObjKind::BoundFunc)
        ) {
            return;
        }
        let attrs = match name {
            "name" => PropAttrs {
                writable: false,
                enumerable: false,
                configurable: true,
            },
            "prototype" => PropAttrs {
                writable: true,
                enumerable: false,
                configurable: false,
            },
            _ => return,
        };
        self.set_prop_attrs(v, name, attrs);
    }
    /// A user-assigned static on a builtin namespace (`Error.prepareStackTrace`).
    pub fn builtin_static(&self, ns: &str, name: &str) -> Option<Value> {
        self.builtin_statics
            .get(ns)
            .and_then(|m| m.get(name).cloned())
    }
    /// Assign a static on a builtin namespace (persists across fresh `Builtin`
    /// handles for the same namespace).
    pub fn set_builtin_static(&mut self, ns: &str, name: &str, val: Value) {
        self.builtin_statics
            .entry(ns.to_string())
            .or_default()
            .insert(name.to_string(), val);
    }
    /// `delete <ns>.<name>` for a script-assigned static. Reports whether the
    /// key was there — without this, `delete Array.prototype.patch` answered
    /// true and left the entry in place, so the patch outlived its own removal.
    pub fn remove_builtin_static(&mut self, ns: &str, name: &str) -> bool {
        self.builtin_statics
            .get_mut(ns)
            .is_some_and(|m| m.shift_remove(name).is_some())
    }
    /// Every namespace a script has assigned a static onto, with that
    /// namespace's assigned keys — the source of the user-added half of
    /// `Object.getOwnPropertyNames(Array.prototype)`.
    pub fn builtin_static_keys(&self, ns: &str) -> Vec<String> {
        self.builtin_statics
            .get(ns)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }
    /// Drop an own property from the side table (`delete arr.foo`,
    /// `delete fn.tag`). Reports whether the key was there.
    pub fn remove_fn_prop(&mut self, v: &Value, name: &str) -> bool {
        match v {
            Value::Obj(i) => self
                .fn_props
                .get_mut(i)
                .map(|m| m.shift_remove(name).is_some())
                .unwrap_or(false),
            _ => false,
        }
    }
    /// Whether `key` is one of the synthesized own properties (`length`,
    /// `name`) of a function, class or bound function.
    fn is_fn_intrinsic_key(&self, v: &Value, key: &str) -> bool {
        matches!(key, "length" | "name")
            && matches!(
                self.kind_of(v),
                Some(ObjKind::Func) | Some(ObjKind::Class) | Some(ObjKind::BoundFunc)
            )
    }
    /// The tombstone key recording `delete fn.<key>` for a synthesized property.
    fn fn_deleted_key(key: &str) -> String {
        format!("@@deleted:{key}")
    }
    /// `delete fn.length` / `delete fn.name`: remember that the synthesized own
    /// property is gone so every reader falls through to `Function.prototype`.
    pub fn mark_fn_intrinsic_deleted(&mut self, v: &Value, key: &str) {
        if self.is_fn_intrinsic_key(v, key) {
            self.set_fn_prop(v, &Self::fn_deleted_key(key), Value::Bool(true));
        }
    }
    /// Whether the synthesized `length`/`name` of `v` has been deleted and not
    /// since redefined (a redefinition stores a real side-table entry).
    pub fn fn_intrinsic_deleted(&self, v: &Value, key: &str) -> bool {
        self.is_fn_intrinsic_key(v, key)
            && self.fn_prop(v, &Self::fn_deleted_key(key)).is_some()
            && self.fn_prop(v, key).is_none()
    }
    /// Whether a write to `key` hits a read-only `length`/`name`: still
    /// synthesized (no stored redefinition) and, for `name`, already non-empty.
    /// An EMPTY name is left writable because the compiler's NamedEvaluation
    /// (SetFunctionName on an anonymous function) assigns it through the same
    /// store as a script assignment.
    pub fn fn_intrinsic_readonly(&self, v: &Value, key: &str) -> bool {
        self.is_fn_intrinsic_key(v, key)
            && self.fn_prop(v, key).is_none()
            && (key == "length"
                || self.fn_intrinsic_deleted(v, key)
                || !self.callable_name(v).is_empty())
    }
    pub fn fn_prop_keys(&self, v: &Value) -> Vec<String> {
        if let Value::Obj(i) = v {
            self.fn_props
                .get(i)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    /// Install an accessor `(get, set)` for `key` on the object `owner`.
    pub fn set_accessor(
        &mut self,
        owner: &Value,
        key: &str,
        get: Option<Value>,
        set: Option<Value>,
    ) {
        if let Value::Obj(i) = owner {
            // Accessors live in their own table, but JS reports own keys in a
            // single insertion order across data AND accessor properties. Drop an
            // ordering marker into the property map so
            // `{ a: 1, get b() {}, c: 3 }` enumerates a, b, c — not a, c, b.
            // The marker is `@@`-prefixed, so it is invisible to every reader.
            let marker = format!("{ORD_MARKER}{key}");
            match self.get_mut(owner) {
                Some(JsObj::Object(props)) => {
                    if !props.contains_key(key) && !props.contains_key(&marker) {
                        props.insert(marker, Value::Undef);
                    }
                }
                // A function or class keeps its own properties in the fn-prop
                // side table, so its ordering marker belongs there. Without it a
                // static accessor enumerated AFTER every static field and method
                // regardless of where the class body declared it: node reports
                // `class A { static s = 2; static get sv(){} static m(){} }` as
                // `['sv', 'm', 's']` — the methods and accessors in source order
                // first, then the fields — and this reported `['m', 's', 'sv']`.
                Some(JsObj::Func(_)) | Some(JsObj::Class(_)) => {
                    let table = self.fn_props.entry(*i).or_default();
                    if !table.contains_key(key) && !table.contains_key(&marker) {
                        table.insert(marker, Value::Undef);
                    }
                }
                _ => {}
            }
            let slot = self
                .accessors
                .entry(*i)
                .or_default()
                .entry(key.to_string())
                .or_insert((None, None));
            if get.is_some() {
                slot.0 = get;
            }
            if set.is_some() {
                slot.1 = set;
            }
        }
    }
    /// The accessor `(get, set)` for `key` directly on `owner` (no chain walk).
    /// Drop an own accessor property entirely, marker and all.
    ///
    /// `delete obj.accessorProp` used to clear only the property map, and an
    /// accessor does not live there — so the delete reported success while the
    /// getter kept answering and `in` kept reporting the key.
    pub fn remove_accessor(&mut self, owner: &Value, key: &str) {
        if let Value::Obj(i) = owner {
            if let Some(m) = self.accessors.get_mut(i) {
                m.shift_remove(key);
            }
        }
        let marker = format!("{ORD_MARKER}{key}");
        match self.get_mut(owner) {
            Some(JsObj::Object(props)) => {
                props.shift_remove(&marker);
            }
            Some(JsObj::Func(_)) | Some(JsObj::Class(_)) => {
                if let Value::Obj(i) = owner {
                    if let Some(t) = self.fn_props.get_mut(i) {
                        t.shift_remove(&marker);
                    }
                }
            }
            _ => {}
        }
    }

    /// Turn an own accessor property into a data property carrying `value`,
    /// keeping its place in the own-key order.
    ///
    /// `set_accessor` records that order with an `@@ord:` marker in the
    /// property map rather than a real key, so deleting the accessor and
    /// inserting the value would append the key at the end instead. Node
    /// reports `{ a: 1, get b() {}, c: 3 }` redefined through
    /// `Object.defineProperty(o, 'b', { value })` as `a, b, c`.
    pub fn accessor_to_data(&mut self, owner: &Value, key: &str, value: Value) {
        if let Value::Obj(i) = owner {
            if let Some(m) = self.accessors.get_mut(i) {
                m.shift_remove(key);
            }
        }
        let marker = format!("{ORD_MARKER}{key}");
        let swap = |map: &mut IndexMap<String, Value>| match map.get_index_of(&marker) {
            Some(pos) => {
                *map = map
                    .iter()
                    .enumerate()
                    .map(|(n, (k, v))| {
                        if n == pos {
                            (key.to_string(), value.clone())
                        } else {
                            (k.clone(), v.clone())
                        }
                    })
                    .collect();
            }
            None => {
                map.insert(key.to_string(), value.clone());
            }
        };
        let fn_table = matches!(
            self.get(owner),
            Some(JsObj::Func(_)) | Some(JsObj::Class(_))
        );
        if fn_table {
            if let Value::Obj(i) = owner {
                swap(self.fn_props.entry(*i).or_default());
            }
        } else if let Some(JsObj::Object(props)) = self.get_mut(owner) {
            swap(props);
        }
    }

    /// Move the per-heap-index bookkeeping of `src` onto `dst`.
    ///
    /// Used when one object becomes another in place (a class extending a
    /// builtin exotic). The prototype link is deliberately NOT moved: `dst`
    /// already points at the leaf class's prototype, which is the one its
    /// methods must resolve through.
    pub fn move_index_state(&mut self, src: u32, dst: u32) {
        if let Some(holes) = self.array_holes.remove(&src) {
            self.array_holes.insert(dst, holes);
        }
        if let Some(attrs) = self.prop_attrs.remove(&src) {
            self.prop_attrs.entry(dst).or_default().extend(attrs);
        }
        if let Some(props) = self.fn_props.remove(&src) {
            self.fn_props.entry(dst).or_default().extend(props);
        }
        if let Some(acc) = self.accessors.remove(&src) {
            self.accessors.entry(dst).or_default().extend(acc);
        }
    }

    /// Whether `owner` itself holds a data property `key`.
    fn owns_data(&self, owner: &Value, key: &str) -> bool {
        match (self.get(owner), owner) {
            (Some(JsObj::Object(props)), _) => props.contains_key(key),
            (_, Value::Obj(i)) => self.fn_props.get(i).is_some_and(|t| t.contains_key(key)),
            _ => false,
        }
    }

    pub fn own_accessor(&self, owner: &Value, key: &str) -> Option<(Option<Value>, Option<Value>)> {
        if let Value::Obj(i) = owner {
            self.accessors.get(i).and_then(|m| m.get(key).cloned())
        } else {
            None
        }
    }

    /// The label `util.inspect` shows in place of an own accessor's value.
    fn accessor_label(&self, owner: &Value, key: &str) -> Option<&'static str> {
        match self.own_accessor(owner, key)? {
            (Some(_), Some(_)) => Some("Getter/Setter"),
            (Some(_), None) => Some("Getter"),
            (None, Some(_)) => Some("Setter"),
            (None, None) => None,
        }
    }

    /// The own accessor-property keys of `owner`, in installation order.
    pub fn own_accessor_keys(&self, owner: &Value) -> Vec<String> {
        match owner {
            Value::Obj(i) => self
                .accessors
                .get(i)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    // ── own-property attributes ──────────────────────────────────────────

    /// Record non-default attributes for `owner[key]`. Storing the default shape
    /// clears the entry so the table only ever holds deviations.
    pub fn set_prop_attrs(&mut self, owner: &Value, key: &str, attrs: PropAttrs) {
        if let Value::Obj(i) = owner {
            if attrs == PropAttrs::default() {
                if let Some(m) = self.prop_attrs.get_mut(i) {
                    m.shift_remove(key);
                }
            } else {
                self.prop_attrs
                    .entry(*i)
                    .or_default()
                    .insert(key.to_string(), attrs);
            }
        }
    }

    /// Copy every recorded property attribute from `from` to `to`. A pass that
    /// rebuilds an object (`JSON.stringify`'s `toJSON` walk) must carry them
    /// across or the copy silently re-exposes non-enumerable slots.
    pub fn copy_prop_attrs(&mut self, from: &Value, to: &Value) {
        if let (Value::Obj(f), Value::Obj(_)) = (from, to) {
            if let Some(m) = self.prop_attrs.get(f).cloned() {
                for (k, a) in m {
                    self.set_prop_attrs(to, &k, a);
                }
            }
        }
    }

    /// The attributes of own property `owner[key]` (all-true when unrecorded).
    pub fn prop_attrs(&self, owner: &Value, key: &str) -> PropAttrs {
        // An array's `length` is the array exotic's own property (10.4.2):
        // never enumerated and never configurable, and writable until
        // `Object.freeze` clears that — which is what stops a `push` from
        // extending a frozen array. Reporting it unconditionally writable made
        // `Object.isFrozen(Object.freeze([]))` false once the elements started
        // being sealed, because `length` was then the one key that never
        // followed.
        if key == "length" && matches!(self.get(owner), Some(JsObj::Array(_))) {
            let writable = match owner {
                Value::Obj(i) => self
                    .prop_attrs
                    .get(i)
                    .and_then(|m| m.get(key))
                    .map(|a| a.writable)
                    .unwrap_or(true),
                _ => true,
            };
            return PropAttrs {
                writable,
                enumerable: false,
                // An ARGUMENTS object's `length` is an ordinary data property
                // (10.4.4.6), so it is configurable where a real array's is
                // not. The two share a backing representation here, so the
                // exotic's attributes have to be told apart explicitly.
                configurable: crate::builtins::is_arguments_h(self, owner),
            };
        }
        match owner {
            Value::Obj(i) => self
                .prop_attrs
                .get(i)
                .and_then(|m| m.get(key))
                .copied()
                .unwrap_or_default(),
            _ => PropAttrs::default(),
        }
    }

    /// Whether own property `owner[key]` shows up in `for-in`/`Object.keys`.
    /// Internal slots (`@@…`) never do.
    pub fn is_enumerable(&self, owner: &Value, key: &str) -> bool {
        !key.starts_with("@@") && self.prop_attrs(owner, key).enumerable
    }

    /// Mark `owner[key]` non-enumerable, leaving it writable/configurable — the
    /// shape of every V8 "hidden but real" own property.
    pub fn hide_prop(&mut self, owner: &Value, key: &str) {
        self.set_prop_attrs(owner, key, PropAttrs::HIDDEN);
    }

    /// Whether a plain `owner[key] = v` assignment is allowed to land. A
    /// non-writable data property silently ignores the write in sloppy mode,
    /// which is the mode every script here runs in; so does adding a *new* key to
    /// a non-extensible object.
    pub fn can_write_prop(&self, owner: &Value, key: &str) -> bool {
        if !self.prop_attrs(owner, key).writable || self.past_fixed_length(owner, key) {
            return false;
        }
        // An intrinsic prototype on the chain may define the name NON-WRITABLE,
        // and those members own no map entry for the walk below to find:
        // `o[Symbol.toStringTag] = 'x'` where `o` inherits from `Map.prototype`
        // is refused in node and was creating an own property here, which then
        // changed the object's brand.
        // The receiver's OWN kind counts too, not only the prototypes an
        // explicit link reaches: a plain array inherits `Array.prototype`
        // implicitly, with no link for the walk to follow, and
        // `a[Symbol.unscopables] = 'x'` is refused there just the same.
        //
        // Restricted to SYMBOL-keyed members. The string-keyed non-writable
        // ones — `Function.prototype.length`/`name`, `String.prototype.length`
        // — are also OWN properties of every instance, so the inherited rule
        // never decides them; applying it anyway blocked `SetFunctionName`
        // itself, and naming the setter in `Object.defineProperty(o, 'v', {set
        // (x) {…}})` then threw.
        if key.starts_with("@@")
            && crate::builtins::own_ctor_name(self, owner)
                .into_iter()
                .chain(crate::builtins::chain_intrinsic_ctors_h(self, owner))
                .any(|c| crate::builtins::is_proto_readonly(c, key))
        {
            return false;
        }
        // 10.1.9.2: with no OWN property, the inherited one decides. A
        // non-writable data property up the chain blocks the write rather than
        // being shadowed — including one on a frozen prototype. Only own
        // attributes were consulted, so `Object.create(frozenBase).f = 2`
        // quietly created an own property node refuses to create.
        //
        // An inherited ACCESSOR does not block: its setter runs, and the write
        // path checks for one before reaching here.
        let has_own = match self.get(owner) {
            Some(JsObj::Object(p)) => p.contains_key(key),
            _ => true,
        };
        if !has_own {
            let mut cur = self.proto_of(owner);
            while let Some(proto) = cur {
                if self.own_accessor(&proto, key).is_some() {
                    break;
                }
                let present =
                    matches!(self.get(&proto), Some(JsObj::Object(p)) if p.contains_key(key));
                if present {
                    if !self.prop_attrs(&proto, key).writable {
                        return false;
                    }
                    break;
                }
                cur = self.proto_of(&proto);
            }
        }
        if self.is_extensible(owner) {
            return true;
        }
        // A non-extensible object refuses a NEW key. Only the plain-object arm
        // could name its own keys, so every other shape answered "own" for any
        // key at all: `Object.freeze(arr).extra = 1` landed, and so did a write
        // to the frozen template object a tagged template hands its tag.
        match self.get(owner) {
            Some(JsObj::Object(p)) => p.contains_key(key),
            Some(JsObj::Array(items)) => {
                key == "length"
                    || key
                        .parse::<usize>()
                        .map(|i| i < items.len())
                        .unwrap_or(false)
                    || self.fn_prop(owner, key).is_some()
            }
            // A RegExp's `lastIndex` is an own property, so a merely
            // NON-EXTENSIBLE regexp still accepts a write to it.
            Some(JsObj::RegExp(_)) => key == "lastIndex" || self.fn_prop(owner, key).is_some(),
            // Every other shape keeps its own properties in the fn-prop side
            // table (a function's statics, a Map's assigned properties), so
            // "does it already own this key" is that table's question. Answering
            // a blanket `true` let a NEW key land on a frozen function and a
            // frozen Map.
            _ => self.fn_prop(owner, key).is_some(),
        }
    }

    /// Whether `key` is an array index at or past the `length` of an array
    /// whose `length` is not writable — an element 10.4.2.1 step 3.b refuses
    /// to add, since adding it would have to grow `length`.
    pub fn past_fixed_length(&self, owner: &Value, key: &str) -> bool {
        match self.get(owner) {
            Some(JsObj::Array(items)) => {
                array_index(key).is_some_and(|i| i as usize >= items.len())
                    && !self.prop_attrs(owner, "length").writable
                    && !crate::builtins::is_arguments_h(self, owner)
            }
            _ => false,
        }
    }

    /// Mark `v` closed to new properties (`Object.preventExtensions`).
    pub fn prevent_extensions(&mut self, v: &Value) {
        if let Value::Obj(i) = v {
            self.non_extensible.insert(*i);
        }
    }

    pub fn is_extensible(&self, v: &Value) -> bool {
        !matches!(v, Value::Obj(i) if self.non_extensible.contains(i))
    }

    /// Whether `v` is closed to new properties or carries any own property
    /// that is not a plain writable, enumerable, configurable data property —
    /// the objects on which a write or delete can be refused.
    pub fn has_integrity_limits(&self, v: &Value) -> bool {
        match v {
            Value::Obj(i) => {
                self.non_extensible.contains(i)
                    || self.prop_attrs.contains_key(i)
                    || self.accessors.contains_key(i)
            }
            _ => false,
        }
    }

    /// Apply `Object.seal` (`freeze == false`) or `Object.freeze` (`true`): close
    /// the object and strip `configurable` — and, when freezing, `writable` —
    /// from every own property, data and accessor alike.
    pub fn seal_object(&mut self, v: &Value, freeze: bool) {
        self.prevent_extensions(v);
        let mut keys = self.integrity_keys(v);
        keys.extend(self.own_accessor_keys(v));
        for k in keys {
            let mut a = self.prop_attrs(v, &k);
            a.configurable = false;
            if freeze {
                a.writable = false;
            }
            self.set_prop_attrs(v, &k, a);
        }
    }

    /// The own DATA-property keys SetIntegrityLevel (7.3.15) walks.
    ///
    /// An array's elements are own properties too, and only the `Object` arm was
    /// walked — so `Object.freeze([1, 2])` sealed nothing: `a[0] = 9` wrote
    /// through, and the elements still reported `writable: true,
    /// configurable: true` while `Object.isFrozen` answered true over an empty
    /// key list. `length` is an own property as well, and freezing it is what
    /// stops a `push` from extending a frozen array.
    fn integrity_keys(&self, v: &Value) -> Vec<String> {
        let side_table_keys = |v: &Value| -> Vec<String> {
            match v {
                Value::Obj(i) => self
                    .fn_props
                    .get(i)
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default(),
                _ => Vec::new(),
            }
        };
        match self.get(v) {
            Some(JsObj::Object(p)) => p.keys().cloned().collect(),
            // A RegExp's only own property is its `lastIndex` cursor, which
            // lives in the `RegExpObj` struct. Without it here `Object.freeze`
            // sealed nothing and a frozen regexp's cursor still moved.
            Some(JsObj::RegExp(_)) => vec!["lastIndex".to_string()],
            // A function's statics and a Map's assigned properties live in the
            // fn-prop side table, and freezing has to reach them too.
            Some(JsObj::Func(_))
            | Some(JsObj::Class(_))
            | Some(JsObj::Map { .. })
            | Some(JsObj::Set { .. })
            | Some(JsObj::Promise { .. }) => side_table_keys(v),
            Some(JsObj::Array(items)) => (0..items.len())
                .map(|i| i.to_string())
                .chain(std::iter::once("length".to_string()))
                // A named property stuck on an array (`a.tag = 't'`, a match
                // array's `.index`/`.groups`) is an own property too, and
                // freezing has to reach it.
                .chain(match v {
                    Value::Obj(i) => self
                        .fn_props
                        .get(i)
                        .map(|m| m.keys().cloned().collect::<Vec<_>>())
                        .unwrap_or_default(),
                    _ => Vec::new(),
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// `Object.isSealed` (`freeze == false`) / `Object.isFrozen` (`true`).
    pub fn is_sealed(&self, v: &Value, freeze: bool) -> bool {
        if self.is_extensible(v) {
            return false;
        }
        let mut keys = self.integrity_keys(v);
        keys.extend(self.own_accessor_keys(v));
        keys.iter().all(|k| {
            let a = self.prop_attrs(v, k);
            !a.configurable && (!freeze || !a.writable)
        })
    }

    /// A fresh unique `Symbol(desc)` value.
    pub fn new_symbol(&mut self, desc: Option<String>) -> Value {
        let id = self.next_symbol;
        self.next_symbol += 1;
        let v = self.alloc(JsObj::Symbol { desc, id });
        self.symbols_by_id.insert(id, v.clone());
        v
    }

    /// The symbol VALUE an internal symbol property key (`@@sym:<id>` or a
    /// well-known `@@iterator`) came from.
    pub fn symbol_of_key(&self, k: &str) -> Option<Value> {
        if let Some(id) = k.strip_prefix("@@sym:").and_then(|i| i.parse::<u64>().ok()) {
            return self.symbols_by_id.get(&id).cloned();
        }
        let name = k.strip_prefix("@@")?;
        WELL_KNOWN_SYMBOLS
            .contains(&name)
            .then(|| {
                self.symbol_registry
                    .get(&format!("@@Symbol.{name}"))
                    .cloned()
            })
            .flatten()
    }

    /// The own symbol-keyed property keys of `v` as SYMBOL values —
    /// `Object.getOwnPropertySymbols` / the symbol half of `Reflect.ownKeys`.
    pub fn own_symbol_keys(&self, v: &Value) -> Vec<Value> {
        let mut keys: Vec<String> = match self.get(v) {
            Some(JsObj::Object(p)) => p.keys().cloned().collect(),
            // An Array/Function receiver has no property map: its non-index own
            // properties — symbol-keyed ones included — live in the fn-prop side
            // table, and are just as much own properties as an object's.
            Some(_) => self.fn_prop_keys(v),
            None => return Vec::new(),
        };
        // A symbol-keyed ACCESSOR is an own property too: it sits in the table
        // as its ordering marker, or — defined on a class body — only in the
        // accessor table, so `Reflect.ownKeys(C.prototype)` omitted the
        // `Symbol.split` of `class C { get [Symbol.split]() {} }`.
        for k in keys.iter_mut() {
            if let Some(real) = k.strip_prefix(ORD_MARKER) {
                *k = real.to_string();
            }
        }
        for k in self.own_accessor_keys(v) {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        let mut seen: Vec<&str> = Vec::new();
        keys.iter()
            .filter(|k| {
                let fresh = !seen.contains(&k.as_str());
                seen.push(k);
                fresh
            })
            .filter_map(|k| self.symbol_of_key(k))
            .collect()
    }

    /// The own SYMBOL-keyed enumerable `(internal key, value)` pairs of `v` —
    /// what `CopyDataProperties` (object spread, `Object.assign`) copies
    /// alongside the string keys, and what `Object.keys` / `for-in` /
    /// `JSON.stringify` deliberately skip.
    pub fn own_symbol_entries(&self, v: &Value) -> Vec<(String, Value)> {
        match self.get(v) {
            Some(JsObj::Object(p)) => p
                .iter()
                .filter(|(k, _)| is_symbol_key(k) && self.prop_attrs(v, k).enumerable)
                .map(|(k, val)| (k.clone(), val.clone()))
                .collect(),
            // Array/Function: the side table (see `own_symbol_keys`).
            Some(_) => self
                .fn_prop_keys(v)
                .into_iter()
                .filter(|k| is_symbol_key(k) && self.prop_attrs(v, k).enumerable)
                .map(|k| {
                    let val = self.fn_prop(v, &k).unwrap_or(Value::Undef);
                    (k, val)
                })
                .collect(),
            None => Vec::new(),
        }
    }
    /// The shared `Symbol.for(key)` value (interned by description).
    pub fn symbol_for(&mut self, key: &str) -> Value {
        if let Some(v) = self.symbol_registry.get(key) {
            return v.clone();
        }
        let s = self.new_symbol(Some(key.to_string()));
        self.symbol_registry.insert(key.to_string(), s.clone());
        s
    }
    /// A process-wide symbol node keeps privately (`events.errorMonitor`): one
    /// identity for every read, described by `desc`, but NOT in the
    /// `Symbol.for` registry, so `Symbol.keyFor` answers `undefined` for it.
    /// It shares the registry map under a `@@Symbol.` key, which
    /// `symbol_registry_key` already excludes.
    pub fn internal_symbol(&mut self, desc: &str) -> Value {
        let key = format!("@@Symbol.@internal:{desc}");
        if let Some(v) = self.symbol_registry.get(&key) {
            return v.clone();
        }
        let s = self.new_symbol(Some(desc.to_string()));
        self.symbol_registry.insert(key, s.clone());
        s
    }
    /// `Symbol.keyFor(sym)`: the registry key `Symbol.for` interned `sym` under,
    /// or `undefined` for a symbol that is not in the registry at all.
    ///
    /// Matched by symbol IDENTITY, not by description — `Symbol.for('k')` and
    /// `Symbol('k')` share a description and only the first is registered. The
    /// `@@Symbol.*` well-known entries are registry-internal and never a
    /// `keyFor` answer, matching node: `Symbol.keyFor(Symbol.iterator)` is
    /// `undefined` there.
    pub fn symbol_registry_key(&mut self, sym: &Value) -> Value {
        let Some(key) = self
            .symbol_registry
            .iter()
            .find(|(k, v)| self.strict_eq(v, sym) && !k.starts_with("@@Symbol."))
            .map(|(k, _)| k.clone())
        else {
            return Value::Undef;
        };
        self.new_str(key)
    }
    /// The well-known `Symbol.iterator` (a fixed shared symbol whose internal
    /// property key is `@@iterator`).
    pub fn well_known_iterator(&mut self) -> Value {
        self.symbol_for("@@Symbol.iterator")
    }
    /// The well-known `Symbol.asyncIterator` (internal key `@@asyncIterator`).
    pub fn well_known_async_iterator(&mut self) -> Value {
        self.symbol_for("@@Symbol.asyncIterator")
    }
    /// A well-known symbol by its ECMAScript name (`toPrimitive`,
    /// `toStringTag`, …). Its internal property key is `@@<name>` — see
    /// [`WELL_KNOWN_SYMBOLS`] and `property_key`.
    ///
    /// Its DESCRIPTION is `Symbol.<name>`, so `String(Symbol.iterator)` prints
    /// `Symbol(Symbol.iterator)` as V8 does, while the registry key keeps the
    /// `@@` prefix — `Symbol.for('Symbol.iterator')` therefore stays a
    /// different symbol, and identification is by id, so a user-made
    /// `Symbol('Symbol.iterator')` is not mistaken for the well-known one.
    pub fn well_known_symbol(&mut self, name: &str) -> Value {
        let key = format!("@@Symbol.{name}");
        if let Some(v) = self.symbol_registry.get(&key) {
            return v.clone();
        }
        let s = self.new_symbol(Some(format!("Symbol.{name}")));
        if let Some(JsObj::Symbol { id, .. }) = self.get(&s) {
            self.well_known_ids.insert(*id, name.to_string());
        }
        self.symbol_registry.insert(key, s.clone());
        s
    }
    /// The internal property-key string for a value used as a key. A `Symbol`
    /// maps to a stable per-symbol string so symbol-keyed props round-trip;
    /// `Symbol.iterator` maps to the sentinel `@@iterator`.
    pub fn property_key(&self, v: &Value) -> String {
        if let Some(JsObj::Symbol { id, .. }) = self.get(v) {
            if let Some(n) = self.well_known_ids.get(id) {
                return format!("@@{n}");
            }
            return format!("@@sym:{id}");
        }
        self.str_of(v)
    }

    pub fn null(&self) -> Value {
        self.null_val.clone()
    }
    pub fn is_null(&self, v: &Value) -> bool {
        matches!(self.get(v), Some(JsObj::Null))
    }

    // ── program loading ──────────────────────────────────────────────────
    pub fn program_offsets(&self) -> (usize, usize) {
        (self.funcs.len(), self.tries.len())
    }
    pub fn load_program(&mut self, funcs: Vec<FuncDef>, tries: Vec<TryDef>) {
        self.funcs.extend(funcs);
        self.tries.extend(tries);
    }
    /// The source text of function `def_id`, when its program kept one.
    pub fn func_source(&self, def_id: usize) -> Option<&str> {
        let d = self.funcs.get(def_id)?;
        let (start, end) = d.span;
        if end == 0 {
            return None;
        }
        self.scripts
            .get(d.script? as usize)?
            .get(start as usize..end as usize)
    }
    pub fn try_def(&self, id: usize) -> Option<TryDef> {
        self.tries.get(id).cloned()
    }

    /// What `try` statement `id` HAS — `(has handler, catch parameter name, has
    /// finalizer)` — without copying its chunks. Running a `try` used to clone
    /// the whole `TryDef`, so a `try` inside a loop deep-copied its block, its
    /// handler and its finalizer on every iteration just to learn its shape.
    pub fn try_shape(&self, id: usize) -> Option<(bool, Option<String>, bool)> {
        let t = self.tries.get(id)?;
        Some((
            t.handler.is_some(),
            t.handler.as_ref().and_then(|(bind, _)| bind.clone()),
            t.finalizer.is_some(),
        ))
    }

    /// One `try` part's bytecode: 0 = block, 1 = handler body, 2 = finalizer.
    /// Reached only when no pooled VM already holds that chunk.
    pub fn try_chunk(&self, id: usize, part: u64) -> Option<Chunk> {
        let t = self.tries.get(id)?;
        match part {
            0 => Some(t.block.clone()),
            1 => t.handler.as_ref().map(|(_, body)| body.clone()),
            _ => t.finalizer.clone(),
        }
    }

    // ── heap allocation / accessors ──────────────────────────────────────
    pub fn alloc(&mut self, obj: JsObj) -> Value {
        self.heap.push(obj);
        Value::Obj((self.heap.len() - 1) as u32)
    }
    pub fn get(&self, v: &Value) -> Option<&JsObj> {
        if let Value::Obj(i) = v {
            self.heap.get(*i as usize)
        } else {
            None
        }
    }
    pub fn get_mut(&mut self, v: &Value) -> Option<&mut JsObj> {
        if let Value::Obj(i) = v {
            self.heap.get_mut(*i as usize)
        } else {
            None
        }
    }
    /// Which variant `v` points at, without copying its contents. Use this in
    /// place of `get(v).cloned()` whenever only the tag is needed — see
    /// [`ObjKind`].
    pub fn kind_of(&self, v: &Value) -> Option<ObjKind> {
        self.get(v).map(JsObj::kind)
    }
    pub fn new_str(&mut self, s: impl Into<String>) -> Value {
        self.alloc(JsObj::Str(s.into()))
    }
    pub fn new_array(&mut self, items: Vec<Value>) -> Value {
        self.alloc(JsObj::Array(items))
    }

    /// Declare a private name: a fresh identity for this evaluation of its class.
    pub fn declare_private_name(&mut self, name: PrivateName) -> PrivateId {
        self.private_names.push(name);
        (self.private_names.len() - 1) as PrivateId
    }

    /// The private element `id` of `recv` itself. Private elements are never
    /// inherited, and any object can carry one: a base constructor may return
    /// whatever object it likes as the instance.
    fn private_element(&self, recv: &Value, id: PrivateId) -> Option<&PrivateElement> {
        match recv {
            Value::Obj(i) => self.private_elements.get(&(*i, id)),
            _ => None,
        }
    }

    /// Whether `recv` carries the private name `id` (`#x in recv`).
    pub fn has_private(&self, recv: &Value, id: PrivateId) -> bool {
        self.private_element(recv, id).is_some()
    }

    /// `PrivateFieldAdd` / `PrivateMethodOrAccessorAdd` (7.3.28-29): `false`
    /// when `obj` already carries `id`.
    fn add_private(&mut self, obj: &Value, id: PrivateId, element: PrivateElement) -> bool {
        match obj {
            Value::Obj(i) => match self.private_elements.entry((*i, id)) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(element);
                    true
                }
                std::collections::hash_map::Entry::Occupied(_) => false,
            },
            _ => false,
        }
    }

    /// Make `class_val` the home class of method `func`, the class its `super`
    /// resolves against.
    fn set_home_class(&mut self, func: &Value, class_val: &Value, is_static: bool) {
        if let Some(JsObj::Func(f)) = self.get_mut(func) {
            f.home_class = Some(class_val.clone());
            f.home_static = is_static;
        }
    }

    /// What V8 calls private name `id` when `in` is given a primitive: an
    /// instance method is looked for by its class's brand.
    pub fn private_in_text(&self, id: PrivateId) -> &str {
        let name = &self.private_names[id as usize];
        match name.brand {
            brand::METHOD => &name.class,
            _ => &name.text,
        }
    }

    /// The source spelling of private name `id`, `#` included.
    pub fn private_text(&self, id: PrivateId) -> &str {
        &self.private_names[id as usize].text
    }

    /// Whether `v` is a function whose own body is SLOPPY — not an arrow, and
    /// with no `'use strict'` of its own or inherited from its script. This is
    /// the receiver test the `arguments`/`caller` poison pill keys on: node
    /// decides by the FUNCTION, never by the code doing the reading.
    pub fn fn_is_sloppy(&self, v: &Value) -> bool {
        match self.get(v) {
            Some(JsObj::Func(fv)) => {
                !fv.is_arrow && !self.funcs.get(fv.def_id).is_some_and(|d| d.strict)
            }
            _ => false,
        }
    }
    pub fn current_strict(&self) -> bool {
        self.frame().strict || self.forced_strict > 0
    }

    /// Run `f` with every write refusal treated as in strict code, whatever the
    /// running function's own mode: a builtin that performs `Set(O, P, V, true)`
    /// (`Object.assign`) throws on a refused write even when called from sloppy
    /// code.
    pub fn with_forced_strict<T>(f: impl FnOnce() -> T) -> T {
        with_host(|h| h.forced_strict += 1);
        let r = f();
        with_host(|h| h.forced_strict -= 1);
        r
    }

    /// Mark the frame about to run as STRICT — used for a program whose own top
    /// level says `'use strict'`, which has no `FuncDef` to carry the flag.
    pub fn set_current_strict(&mut self) {
        if let Some(f) = self.frames.last_mut() {
            f.strict = true;
        }
    }

    /// `C.prototype` of the class whose method is running.
    pub fn current_home_proto(&self) -> Option<Value> {
        match self.get(&self.current_home_class()?) {
            Some(JsObj::Class(c)) => Some(c.proto.clone()),
            _ => None,
        }
    }

    // ── array holes ──────────────────────────────────────────────────────
    //
    // Every read/write of an array's elision set goes through this block. See
    // the `array_holes` field for why the marker lives here rather than in
    // `Value`.

    /// Whether element `i` of array `arr` is an elided element (a "hole"), as
    /// opposed to a stored `undefined`. `false` for anything that is not an
    /// array, and for every index of a dense one.
    pub fn is_hole(&self, arr: &Value, i: usize) -> bool {
        match (arr, ()) {
            (Value::Obj(idx), ()) => self.array_holes.get(idx).is_some_and(|hs| hs.contains(&i)),
            _ => false,
        }
    }

    /// Whether `arr` has any elided element at all — one hash probe, and the
    /// guard every hole-aware code path takes before doing anything slower.
    pub fn has_holes(&self, arr: &Value) -> bool {
        matches!(arr, Value::Obj(i) if self.array_holes.contains_key(i))
    }

    /// `arr`'s hole positions in ASCENDING order, or an empty vec if dense.
    /// Sorted because every consumer (own-key enumeration, `util.inspect`
    /// run-grouping) needs index order, and the backing set has none.
    pub fn hole_indices(&self, arr: &Value) -> Vec<usize> {
        let Value::Obj(i) = arr else {
            return Vec::new();
        };
        let Some(hs) = self.array_holes.get(i) else {
            return Vec::new();
        };
        let mut v: Vec<usize> = hs.iter().copied().collect();
        v.sort_unstable();
        v
    }

    /// Record element `i` of `arr` as elided.
    pub fn mark_hole(&mut self, arr: &Value, i: usize) {
        if let Value::Obj(idx) = arr {
            self.array_holes.entry(*idx).or_default().insert(i);
        }
    }

    /// Record `range` of `arr` as elided (a `new Array(n)`, a `length` grow, or
    /// the gap a write past the end opens).
    pub fn mark_hole_range(&mut self, arr: &Value, range: std::ops::Range<usize>) {
        if range.is_empty() {
            return;
        }
        if let Value::Obj(idx) = arr {
            self.array_holes.entry(*idx).or_default().extend(range);
        }
    }

    /// Element `i` now holds a real value: it is no longer a hole. Every write
    /// to an array index calls this, which is what keeps a stale hole record
    /// from outliving the elision it described.
    pub fn clear_hole(&mut self, arr: &Value, i: usize) {
        let Value::Obj(idx) = arr else { return };
        let Some(hs) = self.array_holes.get_mut(idx) else {
            return;
        };
        hs.remove(&i);
        if hs.is_empty() {
            self.array_holes.remove(idx);
        }
    }

    /// `arr` is dense from here on (`fill` over the whole array, a fresh
    /// dense assignment into an existing handle).
    pub fn clear_holes(&mut self, arr: &Value) {
        if let Value::Obj(idx) = arr {
            self.array_holes.remove(idx);
        }
    }

    /// Copy `src`'s elision set onto `dst`, optionally shifting each position by
    /// `f`. Used by every method that derives a new array whose holes track the
    /// source's (`slice`, `concat`, `map`).
    pub fn copy_holes(&mut self, src: &Value, dst: &Value, f: impl Fn(usize) -> Option<usize>) {
        if !self.has_holes(src) {
            return;
        }
        let moved: rustc_hash::FxHashSet<usize> =
            self.hole_indices(src).into_iter().filter_map(f).collect();
        self.install_holes(dst, moved);
    }

    /// Rewrite `arr`'s own elision set in place: `f(i)` gives the position each
    /// existing hole moves to, or `None` if the mutation removed it. This is the
    /// one primitive behind every structural array mutation — `shift` is
    /// `i.checked_sub(1)`, `unshift(k)` is `i + k`, `reverse` is `len-1-i`, and
    /// `splice` is the general case.
    pub fn remap_holes(&mut self, arr: &Value, f: impl Fn(usize) -> Option<usize>) {
        if !self.has_holes(arr) {
            return;
        }
        let moved: rustc_hash::FxHashSet<usize> =
            self.hole_indices(arr).into_iter().filter_map(f).collect();
        self.install_holes(arr, moved);
    }

    /// Replace `arr`'s elision set outright, dropping the record entirely when
    /// the new set is empty so `has_holes` stays a single negative probe for the
    /// dense case.
    pub fn install_holes(&mut self, arr: &Value, holes: rustc_hash::FxHashSet<usize>) {
        let Value::Obj(idx) = arr else { return };
        if holes.is_empty() {
            self.array_holes.remove(idx);
        } else {
            self.array_holes.insert(*idx, holes);
        }
    }

    /// Forget any hole at or past `len` — what a `pop`, a `length` shrink or a
    /// truncating `splice` leaves behind.
    pub fn truncate_holes(&mut self, arr: &Value, len: usize) {
        self.remap_holes(arr, |i| (i < len).then_some(i));
    }

    /// `util.inspect`'s `formatSpecialArray`: the element strings of a SPARSE
    /// array, where each maximal run of elided positions collapses to a single
    /// `<N empty items>` entry. Returns the entries and whether the last of them
    /// is the `... N more items` tail (which the grid layout must not size a
    /// column to).
    ///
    /// The `maxArrayLength` cap counts ENTRIES, not indices, so a run costs one
    /// slot however long it is — matching node, where `[ ...Array(200) ]`-style
    /// sparse arrays print a single `<200 empty items>`.
    fn inspect_sparse(
        &self,
        v: &Value,
        items: &[Value],
        indent: usize,
        st: &mut InspectCycles,
    ) -> (Vec<String>, bool) {
        let holes: rustc_hash::FxHashSet<usize> = self.hole_indices(v).into_iter().collect();
        let empties = |n: usize| {
            let unit = if n == 1 { "item" } else { "items" };
            format!("<{n} empty {unit}>")
        };
        let mut out: Vec<String> = Vec::new();
        // The first index not yet accounted for by an entry.
        let mut index = 0usize;
        for (i, it) in items.iter().enumerate() {
            if out.len() >= inspect_max_array_length() {
                break;
            }
            if holes.contains(&i) {
                continue;
            }
            if i > index {
                out.push(empties(i - index));
                index = i;
                if out.len() >= inspect_max_array_length() {
                    break;
                }
            }
            out.push(self.inspect_lvl(it, indent + 2, st));
            index = i + 1;
        }
        let remaining = items.len() - index;
        if remaining == 0 {
            return (out, false);
        }
        if out.len() < inspect_max_array_length() {
            // Trailing holes are still `<N empty items>`, not a truncation.
            out.push(empties(remaining));
            (out, false)
        } else {
            let unit = if remaining == 1 { "item" } else { "items" };
            out.push(format!("... {remaining} more {unit}"));
            (out, true)
        }
    }
    pub fn new_object(&mut self, mut props: IndexMap<String, Value>) -> Value {
        // Integer-index keys enumerate ascending-first regardless of the order
        // they were supplied in (object literal, spread, Object.assign result).
        canonicalize_own_keys(&mut props);
        // A map carrying the hidden `@@native` tag IS an instance of that native
        // class, so it hangs off the class prototype rather than
        // `Object.prototype`. Eleven classes — `Hash`, `Cipheriv`,
        // `StringDecoder`, `Script`, `URLSearchParams`, `Console`,
        // `AbortController` among them — built plain objects instead, so
        // `x.constructor.name` read `"Object"` and a chain walk found none of
        // the class's methods. Linking HERE means a construction site cannot
        // forget it; the tag is already in the map at every one of them.
        let tag = props.get("@@native").and_then(|v| self.as_str(v));
        let obj = self.alloc(JsObj::Object(props));
        if let Some(proto) = tag.and_then(|t| self.ensure_ctor_proto(&t)) {
            self.set_proto(&obj, proto);
        }
        obj
    }
    pub fn as_str(&self, v: &Value) -> Option<String> {
        match v {
            Value::Str(s) => Some((**s).clone()),
            Value::Obj(_) => match self.get(v) {
                Some(JsObj::Str(s)) => Some(s.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    // ── scope / names ────────────────────────────────────────────────────
    fn frame(&self) -> &Frame {
        self.frames.last().unwrap()
    }
    fn cur_env(&self) -> Env {
        self.frame().env.clone()
    }

    // ── DAP debug introspection (used only under `--dap`) ────────────────────
    /// Number of active call frames (the debugger's step-depth reference).
    pub fn frame_depth(&self) -> usize {
        self.frames.len()
    }
    /// Record the source line the innermost frame is executing (DAP line hook).
    pub fn set_cur_line(&mut self, line: u32) {
        if let Some(f) = self.frames.last_mut() {
            f.line = line;
        }
    }
    /// V8's `Error.stackTraceLimit` — how many frames a captured stack keeps.
    ///
    /// The default is 10, it is settable, and setting it to 0 is the documented
    /// way to make error construction cheap. It did not exist, so the read was
    /// `undefined` and every stack carried every frame regardless.
    pub fn stack_trace_limit(&self) -> usize {
        match self.builtin_static("Error", "stackTraceLimit") {
            Some(v) => {
                let n = self.to_number(&v);
                if n.is_finite() && n > 0.0 {
                    n as usize
                } else if n.is_nan() || n <= 0.0 {
                    0
                } else {
                    usize::MAX
                }
            }
            None => 10,
        }
    }

    /// The `.stack` tail for an error created right now: one `    at …` line
    /// per live frame, innermost first, in V8's `CallSite` format —
    /// `at f (file:line:col)`, `at new C (…)`, `at Object.m (…)`, and the bare
    /// `at file:line:col` of an anonymous function or a script's top level.
    ///
    /// Each frame's location is the op it was executing when it last called
    /// out (see [`Frame::pos`]), so the innermost frame of a `new Error()` names
    /// the `new` and every outer frame names its call. These are the user's
    /// frames only: node's own loader frames (`Module._compile`, …) and the
    /// frames of native functions (`Array.map (<anonymous>)`) do not exist in
    /// this runtime.
    pub fn stack_frames(&self) -> String {
        self.stack_frames_from(self.frames.len())
    }

    /// [`JsHost::stack_frames`] over the frames below `top` — the error
    /// constructors skip the frames of the subclass constructors that are
    /// building the error, as V8's `SKIP_UNTIL_SEEN` mode does.
    pub fn stack_frames_from(&self, top: usize) -> String {
        let limit = self.stack_trace_limit();
        if limit == 0 {
            return String::new();
        }
        let mut out = String::new();
        // The running context's frames, then — when a generator or async body
        // is running — the frames of each context that resumed it, innermost
        // first. Each item: the frame, whether it is the bottom of its
        // context, and its position.
        let current = self.frames[..top]
            .iter()
            .enumerate()
            .rev()
            .map(|(i, f)| (f, i == 0, self.frame_pos_of(i)));
        let resumers = self
            .outer_frames
            .iter()
            .rev()
            .flat_map(|fs| fs.iter().enumerate().rev().map(|(i, f)| (f, i == 0, f.pos)));
        let shown = current
            .chain(resumers)
            .map(|(f, bottom, pos)| (f, bottom, pos, self.source_location(pos)))
            // The program's own frame once its top level has finished (a
            // timer or a promise reaction runs on it, where node has only its
            // own loop frames) or before it has run anything (a SyntaxError),
            // and the runtime's internal JS.
            .filter(|(f, bottom, pos, loc)| {
                !(*bottom && f.is_module && (self.module_frame_done || *pos == 0))
                    && !loc.as_ref().is_some_and(|l| l.internal)
            })
            .map(|(f, _, _, loc)| (f, loc));
        for (f, loc) in shown.take(limit) {
            let name = self.frame_function_name(f, loc.as_ref().map(|l| l.name));
            out.push_str("\n    at ");
            match (name, loc) {
                (Some(n), Some(l)) => {
                    out.push_str(&format!("{n} ({}:{}:{})", l.name, l.line, l.col))
                }
                (Some(n), None) => out.push_str(&n),
                (None, Some(l)) => out.push_str(&format!("{}:{}:{}", l.name, l.line, l.col)),
                (None, None) => out.push_str("<anonymous>"),
            }
        }
        // With no frame at all there is still V8's one anonymous line. Frames
        // that exist but were left out stand for node's own, which a stack
        // there shows instead.
        if out.is_empty() && top == 0 {
            out.push_str("\n    at <anonymous>");
        }
        out
    }

    /// How V8's `CallSite` names the function of frame `f`
    /// (`CallSiteInfo::GetFunctionName` / `GetTypeName`): `new F` for a
    /// construct call; `Type.f` for a method call on a receiver of type `Type`
    /// (the CommonJS module function is anonymous and called on
    /// `module.exports`, hence `Object.<anonymous>`); a plain `f` when the
    /// receiver is the global object or `undefined`, or the function is an
    /// arrow; nothing for an anonymous function or the top level of an
    /// `[eval]` script or an ES module.
    fn frame_function_name(&self, f: &Frame, script: Option<&str>) -> Option<String> {
        let own = f.owner.as_deref().filter(|n| !n.is_empty());
        if f.new_target.is_some() {
            return Some(format!("new {}", own.unwrap_or("<anonymous>")));
        }
        if f.is_module {
            // A top level. A CommonJS entry file's runs inside node's module
            // wrapper, called on `module.exports`; it is named by its path.
            return match script {
                Some(s) if s.starts_with('/') => Some("Object.<anonymous>".to_string()),
                Some(_) => None,
                None => Some("Object.<anonymous>".to_string()),
            };
        }
        // `GetTypeName`: a function receiver (a static method's class) is
        // named by its own name, anything else by its constructor's.
        let method_type = match &f.this_obj {
            Some(t @ Value::Obj(_)) if !f.arrow && !self.is_global_object(t) => {
                let own_name = match self.get(t) {
                    Some(JsObj::Func(_)) | Some(JsObj::Class(_)) => self.callable_name(t),
                    _ => String::new(),
                };
                Some(match own_name {
                    n if !n.is_empty() => n,
                    _ => match self.ctor_name(t) {
                        n if n.is_empty() => "Object".to_string(),
                        n => n,
                    },
                })
            }
            _ => None,
        };
        match (method_type, own) {
            // `AppendMethodCall` drops the type when the name already starts
            // with it; an accessor (`get g`) prints without one as well.
            (Some(t), Some(n))
                if n.starts_with(&t) || n.starts_with("get ") || n.starts_with("set ") =>
            {
                Some(n.to_string())
            }
            (Some(t), Some(n)) => Some(format!("{t}.{n}")),
            (Some(t), None) => Some(format!("{t}.<anonymous>")),
            (None, Some(n)) => Some(n.to_string()),
            (None, None) => None,
        }
    }

    /// Give `script` the next range of the source address space and return its
    /// base: a [`crate::ast::Pos`] `p` in that script becomes `base + p - 1`, so
    /// one `u32` names a place in any loaded script. Ranges are never reused.
    pub fn register_source(&mut self, script: u32, origin: ScriptOrigin) -> u32 {
        let base = self.source_map.last().map_or(1, |r| r.base + r.len + 1);
        let len = self.scripts[script as usize].len() as u32;
        self.source_map.push(ScriptRange {
            base,
            len,
            script,
            origin,
            line_starts: std::cell::OnceCell::new(),
        });
        base
    }

    /// The position of the first reference to identifier `name` at or after
    /// `pos`, else `pos` itself.
    ///
    /// An identifier carries no position of its own, so an op that reads or
    /// writes a name is placed at its statement; V8 places a `ReferenceError`
    /// at the identifier. The first whole-word occurrence from the statement on
    /// that is not a property name (`o.name`) is the reference evaluated first.
    pub fn name_position(&self, pos: u32, name: &str) -> u32 {
        let Some(r) = pos
            .checked_sub(1)
            .and_then(|_| {
                self.source_map
                    .partition_point(|r| r.base <= pos)
                    .checked_sub(1)
            })
            .map(|i| &self.source_map[i])
        else {
            return pos;
        };
        let Some(text) = self.scripts.get(r.script as usize) else {
            return pos;
        };
        let is_ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        let start = (pos - r.base) as usize;
        let Some(tail) = text.get(start..) else {
            return pos;
        };
        for (at, _) in tail.match_indices(name) {
            let before = text[..start + at].chars().next_back();
            let after = tail[at + name.len()..].chars().next();
            if before.is_some_and(|c| is_ident(c) || c == '.') || after.is_some_and(is_ident) {
                continue;
            }
            return r.base + (start + at) as u32;
        }
        pos
    }

    /// Resolve a source-address-space position (`0`: none) to its script's
    /// name, line, column and line text.
    pub fn source_location(&self, pos: u32) -> Option<SourceLocation<'_>> {
        if pos == 0 {
            return None;
        }
        let r = &self.source_map[self
            .source_map
            .partition_point(|r| r.base <= pos)
            .checked_sub(1)?];
        let text: &str = self.scripts.get(r.script as usize)?;
        let mut off = ((pos - r.base) as usize).min(text.len());
        while !text.is_char_boundary(off) {
            off -= 1;
        }
        let starts = r.line_starts.get_or_init(|| {
            std::iter::once(0)
                .chain(text.match_indices('\n').map(|(i, _)| i as u32 + 1))
                .collect()
        });
        let line_ix = starts.partition_point(|&s| s as usize <= off) - 1;
        let start = starts[line_ix] as usize;
        let end = starts
            .get(line_ix + 1)
            .map_or(text.len(), |&s| s as usize - 1);
        let source_line = text[start..end]
            .strip_suffix('\r')
            .unwrap_or(&text[start..end]);
        // A stack captures up to ten of these per error; most lines are ASCII,
        // whose UTF-16 length is the byte length.
        let prefix = &text[start..off];
        let col = if prefix.is_ascii() {
            prefix.len()
        } else {
            prefix.encode_utf16().count()
        };
        Some(SourceLocation {
            name: &r.origin.name,
            line: (line_ix as u32 + 1)
                .saturating_sub(r.origin.line_shift)
                .max(1),
            col: col as u32 + 1,
            source_line,
            internal: r.origin.internal,
        })
    }

    /// Before the innermost frame changes (a callee's frame is pushed, a
    /// generator's context swapped in or out): move the op position pending
    /// for it (see [`set_op_pos`]) into its [`Frame::pos`].
    fn settle_op_pos(&mut self) {
        let pos = OP_POS.with(|p| p.replace(0));
        if pos != 0 {
            if let Some(f) = self.frames.last_mut() {
                f.pos = pos;
            }
        }
    }

    /// Where frame `i` is: its [`Frame::pos`], or for the innermost frame the
    /// op position still pending for it.
    fn frame_pos_of(&self, i: usize) -> u32 {
        if i + 1 == self.frames.len() {
            let pending = OP_POS.with(|p| p.get());
            if pending != 0 {
                return pending;
            }
        }
        self.frames.get(i).map_or(0, |f| f.pos)
    }

    /// How many frames are live, counting those of the contexts that resumed
    /// the running generator or async body.
    pub fn stack_depth(&self) -> usize {
        self.frames.len() + self.outer_frames.iter().map(Vec::len).sum::<usize>()
    }

    /// Where the innermost frame below `top` is: where an error whose stack
    /// starts there was created.
    pub fn frame_pos_below(&self, top: usize) -> u32 {
        top.checked_sub(1).map_or(0, |i| self.frame_pos_of(i))
    }

    /// The frames an error constructed now captures end below this index.
    ///
    /// An error built through `super()` from a subclass constructor does not
    /// show the constructors that are building it: V8 captures in
    /// `SKIP_UNTIL_SEEN` mode, skipping every frame up to and including the one
    /// running `new.target`, so `new MyErr()` reports the frame that said `new`.
    /// Those are the innermost frames that are derived constructors still
    /// waiting on `super()`, all for the same `new.target`.
    pub fn error_capture_top(&self) -> usize {
        let mut top = self.frames.len();
        let Some(Value::Obj(target)) = self
            .frames
            .last()
            .filter(|f| f.this_state == ThisState::Pending)
            .and_then(|f| f.new_target.clone())
        else {
            return top;
        };
        while top > 0 {
            let f = &self.frames[top - 1];
            match &f.new_target {
                Some(Value::Obj(t)) if *t == target && f.this_state == ThisState::Pending => {
                    top -= 1
                }
                _ => break,
            }
        }
        top
    }

    /// Record that the op at source position `pos` raised `msg` — unless this
    /// is the same raise propagating outward (see [`ThrowSite`]). A raise the
    /// runtime makes (`native`: not a JS `throw`) also keeps the live frames,
    /// for the error object a `catch` or the fatal report builds later.
    pub fn note_raise(&mut self, msg: &str, pos: u32, native: bool) {
        let depth = self.stack_depth();
        if native {
            if let Some(s) = &self.throw_site {
                if s.msg == msg && depth <= s.depth {
                    return;
                }
            }
        }
        if pos != 0 {
            OP_POS.with(|p| p.set(0));
            if let Some(f) = self.frames.last_mut() {
                f.pos = pos;
            }
        }
        let frames = native.then(|| self.stack_frames());
        self.throw_site = Some(ThrowSite {
            msg: msg.to_string(),
            pos,
            end: 0,
            depth,
            frames,
        });
    }

    /// The stack frames an error built from runtime error string `msg` carries:
    /// those live when it was raised, if that raise was recorded, else the
    /// current ones.
    pub fn raise_frames(&self, msg: &str) -> String {
        match &self.throw_site {
            Some(ThrowSite {
                msg: m,
                frames: Some(f),
                ..
            }) if m == msg => f.clone(),
            _ => self.stack_frames(),
        }
    }

    /// The call stack as (frame name, line) pairs, innermost first — for the DAP
    /// `stackTrace`. `owner` carries the function name where known.
    pub fn dbg_stack(&self) -> Vec<(String, u32)> {
        self.frames
            .iter()
            .rev()
            .map(|f| {
                let name = f.owner.clone().unwrap_or_else(|| "<module>".to_string());
                (name, f.line)
            })
            .collect()
    }
    /// The innermost frame's locals as (name, inspect) pairs — for DAP `variables`.
    pub fn dbg_locals(&self) -> Vec<(String, String)> {
        let env = self.cur_env();
        let names: Vec<String> = env.borrow().vars.keys().cloned().collect();
        names
            .into_iter()
            .map(|n| {
                let v = self.read_name(&n).unwrap_or(Value::Undef);
                (n, self.inspect(&v))
            })
            .collect()
    }

    /// Scope-chain read: local + enclosing chain, then globals.
    /// Whether `name` is a module-top-level binding that has not reached its
    /// declaration yet. Separate from [`JsHost::is_tdz`], which answers for a
    /// block-scoped one by inspecting the value it holds.
    pub fn is_tdz_global(&self, name: &str) -> bool {
        self.tdz_globals.contains(name)
    }

    pub fn read_name(&self, name: &str) -> Option<Value> {
        let mut env = Some(self.cur_env());
        while let Some(e) = env {
            if let Some(v) = e.borrow().vars.get(name) {
                return Some(v.clone());
            }
            env = e.borrow().parent.clone();
        }
        self.globals.get(name).cloned()
    }
    /// The global OBJECT's own property `name`, which a script-level lexical
    /// binding is not.
    pub fn read_global(&self, name: &str) -> Option<Value> {
        if self.global_lexicals.contains(name) {
            return None;
        }
        self.globals.get(name).cloned()
    }

    /// Whether `name` is bound anywhere on the scope chain or in the globals —
    /// `read_name(..).is_some()` without cloning the value it finds. The
    /// strict-mode assignment path asks this and nothing else.
    pub fn has_name(&self, name: &str) -> bool {
        let mut env = Some(self.cur_env());
        while let Some(e) = env {
            if e.borrow().vars.contains_key(name) {
                return true;
            }
            env = e.borrow().parent.clone();
        }
        self.globals.contains_key(name)
    }

    /// Assign to an existing binding up the scope chain, else create a global
    /// (JS assignment to an undeclared name targets the global object).
    /// Assign to an existing binding, or create a global. Returns `false` when
    /// the nearest binding is an immutable (`const`) one, which the caller turns
    /// into `TypeError: Assignment to constant variable.` — assigning to a
    /// `const` used to succeed SILENTLY, so code that node rejects ran on with
    /// a mutated constant.
    #[must_use]
    pub fn set_name(&mut self, name: &str, val: Value) -> bool {
        let mut env = Some(self.cur_env());
        while let Some(e) = env {
            // `get_mut`, not `contains_key` + `insert`: overwriting an existing
            // binding hashed the name twice and allocated a fresh `String` key
            // for a key that was already there — once per assignment, so once
            // per loop iteration in any counting loop.
            //
            // The const check runs only at the env that OWNS the name, and the
            // `is_empty` guard settles the common (no consts here) case without
            // hashing the name again.
            let mut b = e.borrow_mut();
            if b.vars.contains_key(name) {
                if !b.consts.is_empty() && b.consts.contains(name) {
                    return false;
                }
                let alias = Self::arguments_alias(&b, name);
                let (stored, mirror) = match alias {
                    Some(_) => (val.clone(), Some(val)),
                    None => (val, None),
                };
                if let Some(slot) = b.vars.get_mut(name) {
                    *slot = stored;
                }
                drop(b);
                if let (Some((args, i)), Some(v)) = (alias, mirror) {
                    self.set_argument_slot(&args, i, v);
                }
                return true;
            }
            drop(b);
            env = e.borrow().parent.clone();
        }
        if self.global_consts.contains(name) {
            return false;
        }
        match self.globals.get_mut(name) {
            Some(slot) => *slot = val,
            None => {
                self.globals.insert(name.to_string(), val);
            }
        }
        true
    }

    /// Whether a `let`/`const`/`class` declared here is a global lexical
    /// binding: a script's top level, outside any block. The entry file is not
    /// one (`module_scope`): node wraps it in a function, so its bindings are
    /// that function's, and the runtime's own JavaScript — which runs in global
    /// scope — never sees a program's `const Reflect = …` as its own `Reflect`.
    fn declares_globally(&self) -> bool {
        let f = self.frame();
        f.is_module && !self.module_scope && Rc::ptr_eq(&f.env, &f.base_env)
    }

    /// Declare a `const` binding: the same placement as [`Self::declare_name`],
    /// plus recording the name as immutable in whichever scope received it.
    pub fn declare_const_name(&mut self, name: &str, val: Value) {
        let to_globals = self.declares_globally();
        self.declare_name(name, val);
        if to_globals {
            self.global_consts.insert(name.to_string());
        } else {
            self.cur_env().borrow_mut().consts.insert(name.to_string());
        }
    }

    /// The value a lexical binding holds between entering its scope and reaching
    /// its declaration — its TEMPORAL DEAD ZONE. One heap object for the whole
    /// process, so the check is a heap-index comparison and the marker cannot be
    /// produced by any JavaScript expression. It never escapes: every path that
    /// could read it throws first.
    pub fn tdz_marker(&mut self) -> Value {
        if let Some(v) = &self.tdz {
            return v.clone();
        }
        let v = self.alloc(JsObj::Builtin("@@tdz".into()));
        self.tdz = Some(v.clone());
        v
    }

    /// Whether `v` is the uninitialized-binding marker.
    pub fn is_tdz(&self, v: &Value) -> bool {
        matches!((&self.tdz, v), (Some(Value::Obj(a)), Value::Obj(b)) if a == b)
    }

    /// Declare `name` in the CURRENT scope as uninitialized, unless that scope
    /// already binds it. Emitted at the top of every scope for each `let`,
    /// `const` and `class` declared directly in it, so a read before the
    /// declaration throws instead of finding an OUTER binding of the same name —
    /// `let x = 1; { x; let x = 2 }` used to read the outer `1`.
    pub fn hoist_tdz(&mut self, name: &str) {
        let marker = self.tdz_marker();
        // At a script's top level a lexical binding lives in `globals`, which is ALSO
        // what backs `globalThis.<name>` — so parking the marker there exposes it
        // to JavaScript, and `const crypto = …` made `globalThis.crypto` read
        // back as the marker. Top-level dead zones are tracked in a separate set
        // that only the name-read path consults.
        if self.declares_globally() {
            if !self.globals.contains_key(name) {
                self.tdz_globals.insert(name.to_string());
            }
            return;
        }
        let env = self.cur_env();
        let mut e = env.borrow_mut();
        if !e.vars.contains_key(name) {
            e.vars.insert(name.to_string(), marker);
        }
    }

    /// Declare a new binding in the current scope (`let`/`const`). At the top of
    /// the module frame there is no local env, so those names become globals; once
    /// a block scope is open the binding belongs to that block.
    pub fn declare_name(&mut self, name: &str, val: Value) {
        if self.declares_globally() {
            self.tdz_globals.remove(name);
            self.global_lexicals.insert(name.to_string());
            self.globals.insert(name.to_string(), val);
        } else {
            self.cur_env()
                .borrow_mut()
                .vars
                .insert(name.to_string(), val);
        }
    }

    /// Declare a `var` (or a hoisted function declaration): FUNCTION-scoped, so it
    /// skips every open block scope and lands in the activation's base env.
    /// Create a hoisted `var` binding, initialised to `undefined`, only when the
    /// name is not already bound in this activation.
    ///
    /// `var` bindings come into existence when the scope is entered, not where
    /// the declaration is written — `f(){ x; var x = 1 }` reads `undefined`
    /// rather than throwing. "If absent" is what keeps a parameter intact: in
    /// `function f(a) { var a; }` the `var` names a binding that already exists
    /// and must not be reset, which is also why a bare `var x;` emits nothing at
    /// its own position.
    pub fn hoist_var_name(&mut self, name: &str) {
        // The ENTRY script's top level is a CommonJS module body, not global
        // scope: node wraps every file in a function, so a top-level `var` is a
        // local of that wrapper. Binding it into the globals map made
        // `var x = 3` at the top of the entry readable as `globalThis.x`, where
        // node says `undefined` — a REQUIRED module already ran inside a real
        // frame and behaved correctly, so only the entry file differed.
        if self.frame().is_module && !self.module_scope {
            self.globals.entry(name.to_string()).or_insert(Value::Undef);
            return;
        }
        let base = self.frame().base_env.clone();
        let mut env = base.borrow_mut();
        if !env.vars.contains_key(name) {
            env.vars.insert(name.to_string(), Value::Undef);
        }
    }

    pub fn declare_var_name(&mut self, name: &str, val: Value) {
        if self.frame().is_module && !self.module_scope {
            self.globals.insert(name.to_string(), val);
            return;
        }
        let base = self.frame().base_env.clone();
        let alias = Self::arguments_alias(&base.borrow(), name);
        if let Some((args, i)) = alias {
            self.set_argument_slot(&args, i, val.clone());
        }
        base.borrow_mut().vars.insert(name.to_string(), val);
    }

    /// Enter a `with` scope whose binding object is `obj`.
    pub fn push_with_scope(&mut self, obj: Value) {
        let child = child_env(self.cur_env());
        child.borrow_mut().with_obj = Some(obj);
        self.frames.last_mut().unwrap().env = child;
    }

    /// Whether the running code sits inside a `with` body.
    pub fn in_with_scope(&self) -> bool {
        let mut env = Some(self.cur_env());
        while let Some(e) = env {
            if e.borrow().with_obj.is_some() {
                return true;
            }
            env = e.borrow().parent.clone();
        }
        false
    }

    /// The private names the enclosing class bodies bind, for a direct `eval`.
    pub fn private_names_in_scope(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut env = Some(self.cur_env());
        while let Some(e) = env {
            let e = e.borrow();
            names.extend(e.vars.keys().filter(|n| crate::ast::is_private(n)).cloned());
            env = e.parent.clone();
        }
        names
    }

    /// The `with` binding objects `name` would be looked up on, innermost first,
    /// stopping at the first ordinary scope that binds it: an inner binding
    /// shadows every object beyond it.
    pub fn with_objects_before_binding(&self, name: &str) -> Vec<Value> {
        let mut out = Vec::new();
        let mut env = Some(self.cur_env());
        while let Some(e) = env {
            let b = e.borrow();
            match &b.with_obj {
                Some(o) => out.push(o.clone()),
                None if b.vars.contains_key(name) => break,
                None => {}
            }
            let parent = b.parent.clone();
            drop(b);
            env = parent;
        }
        out
    }

    /// The `arguments` slot `name` is aliased to in `env`, as `(arguments, index)`.
    fn arguments_alias(env: &EnvData, name: &str) -> Option<(Value, usize)> {
        let m = env.mapped.as_ref()?;
        let i = m.names.iter().position(|n| n == name)?;
        Some((m.arguments.clone(), i))
    }

    /// Store `val` into element `i` of the `arguments` array `args`.
    fn set_argument_slot(&mut self, args: &Value, i: usize, val: Value) {
        if let Some(JsObj::Array(items)) = self.get_mut(args) {
            if let Some(slot) = items.get_mut(i) {
                *slot = val;
            }
        }
    }

    /// Alias the parameters named by `names` (in order) to the `arguments`
    /// object bound in the nearest scope that has one — 10.4.4.7
    /// `CreateMappedArgumentsObject`. Only indices the caller supplied are
    /// mapped, and a name that repeats is mapped at its LAST occurrence only.
    pub fn map_arguments(&mut self, names: &[String]) {
        let mut env = Some(self.cur_env());
        while let Some(e) = env {
            let args = e.borrow().vars.get("arguments").cloned();
            if let Some(args) = args {
                let Value::Obj(id) = args else { return };
                let Some(JsObj::Array(items)) = self.heap.get(id as usize) else {
                    return;
                };
                let argc = items.len();
                let mapped: Vec<String> = names
                    .iter()
                    .enumerate()
                    .take(argc)
                    .map(|(i, n)| {
                        if names[i + 1..].contains(n) {
                            String::new()
                        } else {
                            n.clone()
                        }
                    })
                    .collect();
                e.borrow_mut().mapped = Some(Box::new(MappedArgs {
                    arguments: args,
                    names: mapped,
                }));
                self.mapped_arg_envs.insert(id, e.clone());
                return;
            }
            env = e.borrow().parent.clone();
        }
    }

    /// `arguments[i] = v` on a mapped object: write the aliased parameter too.
    pub fn write_mapped_argument(&mut self, args: &Value, i: usize, val: &Value) {
        let Value::Obj(id) = args else { return };
        let Some(env) = self.mapped_arg_envs.get(id).cloned() else {
            return;
        };
        let name = match env.borrow().mapped.as_ref() {
            Some(m) => m.names.get(i).filter(|n| !n.is_empty()).cloned(),
            None => None,
        };
        if let Some(n) = name {
            if let Some(slot) = env.borrow_mut().vars.get_mut(&n) {
                *slot = val.clone();
            }
        }
    }

    /// After an `Array.prototype` mutator rewrote a mapped `arguments` object's
    /// elements in place, push every still-aliased element into its parameter.
    pub fn sync_arguments_to_params(&mut self, args: &Value) {
        let Value::Obj(id) = args else { return };
        let Some(env) = self.mapped_arg_envs.get(id).cloned() else {
            return;
        };
        let items = match self.heap.get(*id as usize) {
            Some(JsObj::Array(items)) => items.clone(),
            _ => return,
        };
        let names = match env.borrow().mapped.as_ref() {
            Some(m) => m.names.clone(),
            None => return,
        };
        for (i, n) in names.iter().enumerate() {
            if let (false, Some(v)) = (n.is_empty(), items.get(i)) {
                if let Some(slot) = env.borrow_mut().vars.get_mut(n) {
                    *slot = v.clone();
                }
            }
        }
    }

    /// `delete arguments[i]`: the index stops aliasing its parameter.
    pub fn unmap_argument(&mut self, args: &Value, i: usize) {
        let Value::Obj(id) = args else { return };
        if let Some(env) = self.mapped_arg_envs.get(id) {
            if let Some(m) = env.borrow_mut().mapped.as_mut() {
                if let Some(n) = m.names.get_mut(i) {
                    n.clear();
                }
            }
        }
    }

    /// Enter a fresh block scope.
    pub fn push_scope(&mut self) {
        let env = self.cur_env();
        self.frames.last_mut().unwrap().env = child_env(env);
    }

    /// Open a scope that is also the activation's VARIABLE environment, and
    /// return the previous one so the caller can restore it.
    ///
    /// A block scope is not enough for a strict direct `eval`: `var` and a
    /// hoisted function declaration bind to `base_env`, so they walked straight
    /// past a plain `push_scope` and still landed in the caller's function
    /// scope. Only `let`/`const` were contained.
    pub fn push_var_scope(&mut self) -> Env {
        let env = child_env(self.cur_env());
        let f = self.frames.last_mut().unwrap();
        let prev = std::mem::replace(&mut f.base_env, env.clone());
        f.env = env;
        prev
    }

    /// Restore the variable environment a `push_var_scope` replaced.
    pub fn pop_var_scope(&mut self, prev: Env) {
        let f = self.frames.last_mut().unwrap();
        f.env = prev.clone();
        f.base_env = prev;
    }

    /// Leave the innermost block scope (never pops past the activation's base).
    pub fn pop_scope(&mut self) {
        let cur = self.cur_env();
        if Rc::ptr_eq(&cur, &self.frame().base_env) {
            return;
        }
        let parent = cur.borrow().parent.clone();
        if let Some(p) = parent {
            self.frames.last_mut().unwrap().env = p;
        }
    }

    /// Replace the innermost block scope with a fresh copy of its bindings — the
    /// per-iteration environment a `for (let i …)` loop creates, so a closure made
    /// in one iteration keeps that iteration's value.
    pub fn copy_scope(&mut self) {
        let cur = self.cur_env();
        if Rc::ptr_eq(&cur, &self.frame().base_env) {
            return;
        }
        let parent = cur.borrow().parent.clone();
        let fresh = new_env(parent);
        fresh.borrow_mut().vars = cur.borrow().vars.clone();
        self.frames.last_mut().unwrap().env = fresh;
    }

    /// The current block-scope env, for save/restore across a nested chunk.
    pub fn scope_snapshot(&self) -> Env {
        self.cur_env()
    }
    pub fn restore_scope(&mut self, env: Env) {
        self.frames.last_mut().unwrap().env = env;
    }
    pub fn set_global(&mut self, name: &str, val: Value) {
        self.globals.insert(name.to_string(), val);
    }

    // ── output capture ───────────────────────────────────────────────────
    //
    // Every write a *program* makes — `console.log`, `process.stdout.write`,
    // `print` — funnels through `write_out`, so turning capture on redirects all
    // of them at once. Diagnostics the runtime itself emits (the REPL banner, a
    // crash traceback from `main`) deliberately do not: they belong to the
    // process, not to the program.

    /// Start capturing program output in-process. Any text already captured is
    /// discarded, so each run starts clean.
    pub fn begin_capture(&mut self) {
        self.capture = Some(Vec::new());
        self.capture_stderr = true;
    }

    /// Like [`begin_capture`], but only stdout is captured; stderr writes
    /// (`console.error`, `process.stderr.write`) still reach the process.
    ///
    /// [`begin_capture`]: JsHost::begin_capture
    pub fn begin_stdout_capture(&mut self) {
        self.capture = Some(Vec::new());
        self.capture_stderr = false;
    }

    /// Make `input` the program's standard input: `process.stdin`,
    /// `fs.readFileSync(0)`, `fs.readSync(0, …)` and `readline` all read it
    /// instead of the process stdin.
    pub fn set_stdin(&mut self, input: &[u8]) {
        self.stdin = Some(std::io::Cursor::new(input.to_vec()));
    }

    /// Stop capturing and take everything written since [`begin_capture`],
    /// returning the empty string when capture was not on. The captured bytes
    /// are rendered lossily: this API hands back a `String`, so a program that
    /// wrote non-UTF-8 gets `U+FFFD` here even though the same write reaches a
    /// real stdout byte-exact. Use [`end_capture_bytes`] to keep those bytes.
    ///
    /// [`begin_capture`]: JsHost::begin_capture
    /// [`end_capture_bytes`]: JsHost::end_capture_bytes
    pub fn end_capture(&mut self) -> String {
        String::from_utf8_lossy(&self.capture.take().unwrap_or_default()).into_owned()
    }

    /// Stop capturing and take the raw bytes, without the lossy transcription
    /// [`end_capture`] applies.
    ///
    /// [`end_capture`]: JsHost::end_capture
    pub fn end_capture_bytes(&mut self) -> Vec<u8> {
        self.capture.take().unwrap_or_default()
    }

    /// Whether output is being captured — the one thing a caller needs to know
    /// before asking the real stream a question (`isTTY`, cursor position).
    pub fn capturing(&self) -> bool {
        self.capture.is_some()
    }

    /// Write program output: into the capture buffer when capturing, else to the
    /// process stream `stderr` selects. `s` is written verbatim — callers add
    /// their own line ending, as `console.log` does and `process.stdout.write`
    /// does not.
    pub fn write_out(&mut self, s: &str, stderr: bool) {
        self.write_out_bytes(s.as_bytes(), stderr);
    }

    /// Write program output as raw BYTES. `process.stdout.write(buf)` hands Node
    /// a byte string and Node writes it through untouched, so a `Buffer` holding
    /// `ff fe 41` reaches stdout as those three bytes. Routing it through a Rust
    /// `String` first replaced every non-UTF-8 byte with `U+FFFD` — three bytes
    /// became seven — so the byte path exists separately from [`write_out`].
    ///
    /// [`write_out`]: JsHost::write_out
    pub fn write_out_bytes(&mut self, bytes: &[u8], stderr: bool) {
        if let Some(buf) = &mut self.capture {
            if !stderr || self.capture_stderr {
                buf.extend_from_slice(bytes);
                return;
            }
        }
        use std::io::Write as _;
        if stderr {
            let mut e = std::io::stderr();
            let _ = e.write_all(bytes);
            let _ = e.flush();
        } else {
            let mut o = std::io::stdout();
            let _ = o.write_all(bytes);
            let _ = o.flush();
        }
    }
    pub fn del_name(&mut self, name: &str) {
        if self
            .cur_env()
            .borrow_mut()
            .vars
            .shift_remove(name)
            .is_some()
        {
            return;
        }
        self.globals.shift_remove(name);
    }

    pub fn current_this(&self) -> Option<Value> {
        self.frame().this_obj.clone()
    }

    /// The running activation's [`ThisState`].
    pub fn this_state(&self) -> ThisState {
        self.frame().this_state
    }

    /// Mark the next user-function activation as a derived constructor.
    pub fn mark_next_call_derived_ctor(&mut self) {
        self.derived_ctor_next = true;
    }

    /// BindThisValue (9.1.1.3.1) for a `super()` that has just returned: the
    /// nearest derived-constructor activation becomes `Bound`. That is the top
    /// frame, or — for `super()` inside an arrow — the constructor below the
    /// arrow's own frame. `false` when it was already bound: the second call.
    pub fn bind_super_this(&mut self) -> bool {
        let Some(f) = self
            .frames
            .iter_mut()
            .rev()
            .find(|f| f.this_state != ThisState::Plain)
        else {
            return true;
        };
        if f.this_state == ThisState::Bound {
            return false;
        }
        f.this_state = ThisState::Bound;
        true
    }

    /// The object a `super()` call substituted for the instance, if any.
    ///
    /// `construct_class` allocates the instance up front, so when a base
    /// constructor RETURNS an object the substitution happens deep inside the
    /// VM, after that allocation. This carries it back out. Each
    /// `construct_class` saves and restores the previous value around its own
    /// run, so a `new` inside a constructor body cannot steal it.
    pub fn take_super_replacement(&mut self) -> Option<Value> {
        self.super_replacement.take()
    }

    pub fn swap_super_replacement(&mut self, v: Option<Value>) -> Option<Value> {
        std::mem::replace(&mut self.super_replacement, v)
    }

    /// Rebind the running activation's `this`.
    ///
    /// Only `super()` does this: when the parent constructor RETURNS an object,
    /// 15.7.15 makes that object the derived instance, so the rest of the
    /// derived constructor has to write to it rather than to the one allocated
    /// before the call.
    pub fn set_current_this(&mut self, v: Value) {
        if let Some(f) = self.frames.last_mut() {
            f.this_obj = Some(v.clone());
        }
        self.super_replacement = Some(v);
    }
    /// The callbacks to run for `event`, consuming any `once` registration in
    /// the same step — so a listener that re-emits the event cannot re-enter a
    /// one-shot handler.
    /// Whether any `process.on(event)` listener is registered.
    pub fn has_process_listeners(&self, event: &str) -> bool {
        self.process_listeners
            .get(event)
            .is_some_and(|l| !l.is_empty())
    }

    pub fn take_process_listeners(&mut self, event: &str) -> Vec<Value> {
        let Some(list) = self.process_listeners.get_mut(event) else {
            return Vec::new();
        };
        let fired: Vec<Value> = list.iter().map(|l| l.f.clone()).collect();
        list.retain(|l| !l.once);
        fired
    }

    /// Bind the TOP-LEVEL `this` — the value a `this` outside any function sees.
    ///
    /// Node answers differently per entry point and both answers are objects:
    /// `node f.js` runs a CommonJS module, so top-level `this` is
    /// `module.exports`; `node -e` and `node -` run a Script, so it is
    /// `globalThis`. Verified on node v26.7.0 —
    /// `console.log(this === globalThis, this === module.exports)` is
    /// `false true` from a file and `true false` from `-e` and from stdin. It
    /// was `undefined` at every entry point here, so `this.x = 1` at module
    /// scope threw instead of populating the exports object.
    ///
    /// Only the base frame is touched: a plain function call still gets its own
    /// (`undefined`) binding rather than inheriting this one.
    pub fn set_top_this(&mut self, v: Value) {
        if let Some(f) = self.frames.first_mut() {
            f.this_obj = Some(v);
        }
    }
    pub fn current_env_capture(&self) -> Env {
        self.frame().env.clone()
    }
    pub fn current_new_target(&self) -> Option<Value> {
        self.frame().new_target.clone()
    }
    fn current_home_class(&self) -> Option<Value> {
        self.frame().home_class.clone()
    }

    /// The running method's `(home_class, is_static, home_object)` — its
    /// `super` binding, which an arrow captures at creation the way it captures
    /// `this`, and which the `super.x` lookup in `b_super_get` needs outside the
    /// host borrow.
    pub fn super_home(&self) -> (Option<Value>, bool, Option<Value>) {
        let f = self.frame();
        (f.home_class.clone(), f.home_static, f.home_object.clone())
    }

    /// The super constructor for a running constructor's `super(...)`, derived
    /// from the frame's home class. `None`
    /// for a BASE class (no heritage, so `super()` is a syntax-level misuse) and
    /// otherwise GetSuperConstructor (15.7.15 / 13.3.7.2): the home class's
    /// CURRENT `[[Prototype]]`, which `Object.setPrototypeOf` can have replaced
    /// since the `extends` clause ran — `null` when there is none.
    pub fn super_constructor(&self) -> Option<Value> {
        let cv = self.current_home_class()?;
        match self.get(&cv) {
            Some(JsObj::Class(c)) if c.parent.is_some() => {
                Some(self.class_ctor_parent(&cv).unwrap_or_else(|| self.null()))
            }
            _ => None,
        }
    }

    /// A class constructor's own `[[Prototype]]` when it is not
    /// `Function.prototype`: what `Object.setPrototypeOf(C, p)` last installed,
    /// else the `extends` value (ClassDefinitionEvaluation 15.7.14 step 6 makes
    /// the parent constructor the class's prototype). `None` for a class whose
    /// `[[Prototype]]` is `Function.prototype` (a base class, or `extends null`)
    /// or was set to `null`. Every walk up the constructor side — statics,
    /// static accessors, `super(...)`, static `super.x` — goes through here so a
    /// re-parented class is seen the same way by all of them.
    pub fn class_ctor_parent(&self, class_val: &Value) -> Option<Value> {
        if self.has_null_proto(class_val) {
            return None;
        }
        if let Some(p) = self.proto_of(class_val) {
            return Some(p);
        }
        match self.get(class_val) {
            Some(JsObj::Class(c)) => c.parent.clone().filter(|p| !self.is_null(p)),
            _ => None,
        }
    }

    /// Resolve `super.name` to either the parent-prototype getter (to be invoked
    /// by the caller, outside any host borrow) or a directly-usable value.
    /// The object `super.x` is looked up on: the prototype of the running
    /// method's home object.
    ///
    /// A shorthand method in an OBJECT LITERAL resolves `super` through its
    /// home object's prototype; only a class method has a home CLASS. A STATIC
    /// method's home object is the constructor, so `super.x` reads off the
    /// parent CONSTRUCTOR; an instance method's is the prototype object, so it
    /// reads off the parent's prototype.
    fn super_target(&self) -> Option<Value> {
        if let Some(home) = self.frame().home_object.clone() {
            return Some(self.proto_of(&home).unwrap_or(Value::Undef));
        }
        // GetSuperBase (9.1.1.3.5) reads the home object's CURRENT
        // `[[Prototype]]`, so a class re-parented with `Object.setPrototypeOf`
        // (on the constructor or on its `prototype`) resolves `super.x` against
        // the new parent, not the `extends` value.
        let cv = self.current_home_class()?;
        let proto = match self.get(&cv) {
            Some(JsObj::Class(c)) if c.parent.is_some() => c.proto.clone(),
            _ => return None,
        };
        if self.frame().home_static {
            self.class_ctor_parent(&cv)
        } else {
            Some(self.proto_of(&proto).unwrap_or(Value::Undef))
        }
    }

    /// The accessor `super.name = v` finds: `Some(Some(setter))` runs,
    /// `Some(None)` is a getter-only property that refuses the write, and
    /// `None` means no accessor, so the write lands on `this` as a data
    /// property (OrdinarySet with the receiver, 10.1.9.2).
    pub fn super_setter(&self, name: &str) -> Option<Option<Value>> {
        let target = self.super_target()?;
        lookup_accessor(self, &target, name).map(|(_, setter)| setter)
    }

    pub fn super_resolve(&self, name: &str) -> SuperRef {
        let Some(target) = self.super_target() else {
            return SuperRef::Data(Value::Undef);
        };
        if let Some((Some(getter), _)) = lookup_accessor(self, &target, name) {
            return SuperRef::Getter(getter);
        }
        if let Some(v) = lookup_chain(self, &target, name) {
            return SuperRef::Data(v);
        }
        // A static method lives in the fn-prop side table, not the property map.
        SuperRef::Data(self.fn_prop(&target, name).unwrap_or(Value::Undef))
    }

    // ── signals / errors ─────────────────────────────────────────────────
    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }
    pub fn raise_str(&mut self, class: &str, msg: &str) -> String {
        let s = if msg.is_empty() {
            class.to_string()
        } else {
            format!("{class}: {msg}")
        };
        self.error = Some(s.clone());
        s
    }
}

// ── error constructors ───────────────────────────────────────────────────────

pub fn type_error(msg: &str) -> String {
    format!("TypeError: {msg}")
}
pub fn ref_error(name: &str) -> String {
    // A CommonJS wrapper name referenced from an ES module (`esm::lower`
    // renames it so that it resolves to nothing) is reported by its own name.
    let name = name
        .strip_prefix(crate::esm::CJS_FREE_PREFIX)
        .unwrap_or(name);
    format!("ReferenceError: {name} is not defined")
}

/// The error a read of a lexical binding still in its TEMPORAL DEAD ZONE
/// raises. Distinct from [`ref_error`] on purpose: node says which of the two
/// happened, and the difference is how a reader tells a misspelled name from a
/// `let` used above its declaration.
pub fn tdz_error(name: &str) -> String {
    format!("ReferenceError: Cannot access '{name}' before initialization")
}
pub fn range_error(msg: &str) -> String {
    format!("RangeError: {msg}")
}

/// V8's `String::kMaxLength` on a 64-bit build, in UTF-16 code units — the
/// largest string the engine will materialize.
///
/// Measured on node v26.7.0 (darwin arm64):
/// `require('buffer').constants.MAX_STRING_LENGTH` is `536870888`,
/// `'a'.repeat(536870888)` succeeds with that length, and
/// `'a'.repeat(536870889)` is `RangeError: Invalid string length`.
pub const MAX_STRING_LENGTH: usize = 536_870_888;

/// The error V8 raises for a string operation whose RESULT would exceed
/// [`MAX_STRING_LENGTH`]. It is raised from the length arithmetic, before any
/// allocation: `'a'.repeat(2**40)` throws promptly on node where node-js used to
/// sit building a 1 TiB `String` until it was killed.
pub fn invalid_string_length() -> String {
    range_error("Invalid string length")
}

/// `ToUint32`-validated array length — ECMA-262 10.4.2.2 `ArrayCreate` step 1
/// and 10.4.2.4 `ArraySetLength` step 3.
///
/// A length is legal only if `ToUint32(v)` equals `ToNumber(v)` exactly, so
/// `-1`, `1.5`, `NaN`, `Infinity`, `'x'` and `2**32` are all
/// `RangeError: Invalid array length` while `'3'` is `3` and `-0` is `0`
/// (measured on node v26.7.0: `new Array(-0).length` is `0`, `a.length = '3'`
/// leaves `3`, `a.length = 'x'` throws). node-js validated none of them — it
/// built `[-1]` from `new Array(-1)`, silently ignored `a.length = -1`, and sat
/// materializing four billion elements for `a.length = 2**32`.
pub fn to_array_length(v: &Value) -> Result<usize, String> {
    // 10.4.2.4 steps 2-3 run TWO conversions: `ToUint32(value)` and then
    // `ToNumber(value)`, compared against each other. Both are observable — a
    // counting `valueOf` sees two calls in node and saw one here — and the
    // second is what makes `arr.length = 1.5` a RangeError rather than 1.
    let u32_pass = to_number_value(v)?;
    let n = to_number_value(v)?;
    let _ = u32_pass;
    // `ToUint32`: truncate toward zero, then modulo 2^32.
    let u = if n.is_finite() {
        (n.trunc() as i64).rem_euclid(1i64 << 32) as u32
    } else {
        0
    };
    // `-0` compares equal to `0` here, which is what makes `new Array(-0)` legal.
    if (u as f64) != n {
        return Err(range_error("Invalid array length"));
    }
    Ok(u as usize)
}

/// A Node *coded* error raised from the JS layer: `Name [ERR_CODE]: message`.
///
/// `builtins::synth_error` parses that head back apart, so the bracketed code
/// becomes the enumerable `err.code` that `err.code === 'ERR_INVALID_URL'`-style
/// handling reads. Writing the head by hand at each throw site is what left a
/// dozen of them with `err.code === undefined` while the message matched.
///
/// Use this for errors Node raises from `lib/internal/errors.js`, whose `.name`
/// is left bracketed while the stack is captured and therefore shows up in both
/// `String(err)` and `err.stack` — measured on v26.7.0:
///
/// ```text
/// process.exit(1.5) -> RangeError [ERR_OUT_OF_RANGE]: The value of "code" …
/// ```
pub fn coded_error(class: &str, code: &str, msg: &str) -> String {
    format!("{class} [{code}]: {msg}")
}

/// The marker `plain_coded_error` hides a code behind, and `synth_error` strips.
pub const CODE_MARK: &str = "\u{1}code:";

/// Marks an error string as a `DOMException` carrying a WHATWG error NAME
/// rather than one of the ECMAScript error classes. WebCrypto and the abort
/// APIs reject with these, and the name (`NotSupportedError`) is not a class
/// `synth_error` could otherwise recognise.
pub const DOM_MARK: &str = "\u{1}dom:";

/// A `DOMException` error string: `name` is the WHATWG error name.
pub fn dom_error(name: &str, msg: &str) -> String {
    format!("{DOM_MARK}{name}\u{1}{msg}")
}

/// A Node coded error raised from the *native* layer: `.code` is set, but the
/// name is never bracketed, so `String(err)` is the plain `Name: message`.
///
/// The distinction is observable and is not a stylistic choice — on v26.7.0,
/// `String(new URL("/x") error)` is `TypeError: Invalid URL` with
/// `.code === 'ERR_INVALID_URL'`, while the JS-layer `process.exit(1.5)` error
/// brackets its code into the very same two reads. Encoding both through one
/// `Name [CODE]:` head would have to pick one and be wrong about the other.
///
/// The code rides in a marker at the head of the message rather than in the
/// error class, because the class text is exactly what must NOT carry it. The
/// marker is an internal wire format between a throw site and `synth_error`; it
/// never survives into a `.message`.
pub fn plain_coded_error(class: &str, code: &str, msg: &str) -> String {
    format!("{class}: {CODE_MARK}{code}\u{1}{msg}")
}

/// Marks the start of the extra string own properties a
/// [`plain_coded_error_with`] error carries after its message.
pub const FIELDS_MARK: char = '\u{2}';

/// [`plain_coded_error`] plus extra enumerable string own properties, set after
/// `code` in the order given — `new URL('x', 'nope')` throws with
/// `Object.keys(e)` reading `["code","input","base"]`.
///
/// Each field is `key\u{3}<byte length>\u{3}value`, so a value (a URL input is
/// arbitrary user text) may carry any character, the separators included.
pub fn plain_coded_error_with(
    class: &str,
    code: &str,
    msg: &str,
    fields: &[(&str, &str)],
) -> String {
    let mut s = plain_coded_error(class, code, msg);
    s.push(FIELDS_MARK);
    for (k, v) in fields {
        s.push_str(&format!("{k}\u{3}{}\u{3}{v}", v.len()));
    }
    s
}

/// An error string as a person reads it: `TypeError: Invalid URL`, with the
/// internal code and field markers of [`plain_coded_error`] /
/// [`plain_coded_error_with`] removed. An uncaught native error is printed
/// from its string, and printed the wire format (`\u{1}code:ERR_INVALID_URL…`).
pub fn plain_error_text(e: &str) -> String {
    let Some(i) = e.find(CODE_MARK) else {
        return e.to_string();
    };
    let (head, rest) = e.split_at(i);
    match rest[CODE_MARK.len()..].split_once('\u{1}') {
        Some((_, m)) => format!("{head}{}", split_error_fields(m).0),
        None => e.to_string(),
    }
}

/// Split a [`plain_coded_error_with`] message back into the message and its
/// fields. A message with no field mark comes back whole with no fields.
pub fn split_error_fields(msg: &str) -> (&str, Vec<(&str, &str)>) {
    let Some((head, mut rest)) = msg.split_once(FIELDS_MARK) else {
        return (msg, Vec::new());
    };
    let mut fields = Vec::new();
    while let Some((k, tail)) = rest.split_once('\u{3}') {
        let Some((len, tail)) = tail.split_once('\u{3}') else {
            break;
        };
        let Ok(len) = len.parse::<usize>() else { break };
        let Some(v) = tail.get(..len) else { break };
        fields.push((k, v));
        rest = &tail[len..];
    }
    (head, fields)
}

/// `TypeError [ERR_INVALID_ARG_TYPE]: The "<name>" <kind> must be of type
/// <expected>. Received …` — Node's single most common argument rejection.
pub fn invalid_arg_type(name: &str, kind: &str, expected: &str, v: &Value) -> String {
    coded_error(
        "TypeError",
        "ERR_INVALID_ARG_TYPE",
        &format!(
            "The \"{name}\" {kind} must be of type {expected}. Received {}",
            crate::stdlib::received_desc(v)
        ),
    )
}

// ── the fusevm run plumbing ──────────────────────────────────────────────────

thread_local! {
    static DEBUG_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Enable/disable DAP debug execution (`node --dap`).
pub fn set_debug_mode(on: bool) {
    DEBUG_MODE.with(|d| d.set(on));
}

// ── join cycle detection ─────────────────────────────────────────────────────

thread_local! {
    /// Heap handles whose join is in progress, innermost last — V8's JoinStack.
    static JOIN_STACK: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// V8's `JoinStackPush`: record that `v` is being joined, or report `false` if
/// it already is.
///
/// `Array.prototype.join` (and `toString`/`toLocaleString`, which route through
/// it) is the one place the language walks an object graph with no depth bound,
/// so every engine cuts re-entrance here: a receiver already on the stack
/// contributes the EMPTY STRING rather than recursing. Measured on node v26.7.0,
/// `const a=[1]; a.push(a); a.push(2); a.join('-')` is `"1--2"`, and
/// `String(a)`/`` `${a}` `` on `a=[a]` are both `""`. node-js had no such cut and
/// recursed until the native stack overflowed, ABORTING the process (exit 134) —
/// uncatchable, where node returns a string.
///
/// Only re-entrance is cut, not repetition: `[a,a].join('|')` still renders `a`
/// twice, because the first render pops before the second pushes.
///
/// A `true` return MUST be paired with [`join_stack_pop`].
pub fn join_stack_push(v: &Value) -> bool {
    match v {
        Value::Obj(i) => JOIN_STACK.with(|s| {
            let mut s = s.borrow_mut();
            if s.contains(i) {
                false
            } else {
                s.push(*i);
                true
            }
        }),
        _ => true,
    }
}

/// Pop the innermost [`join_stack_push`].
pub fn join_stack_pop() {
    JOIN_STACK.with(|s| {
        s.borrow_mut().pop();
    });
}

// ── native stack guard ───────────────────────────────────────────────────────

thread_local! {
    /// Lowest stack address a nested run may start from, or 0 before the
    /// running thread's bounds have been measured. Cached because the pthread
    /// query is a syscall-free but non-trivial read and this is on every call.
    static STACK_FLOOR: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Stack left unusable below the floor, as a fraction of the whole stack: the
/// throw itself still has to unwind, build an `Error`, capture `.stack` and run
/// whatever `catch` receives it, all of which needs room *below* the deepest
/// call that was allowed.
const STACK_RESERVE_DIVISOR: usize = 8;
/// Floor of that reserve, for a thread whose stack is small enough that an
/// eighth of it would not cover the unwind.
const STACK_RESERVE_MIN: usize = 512 * 1024;
/// Reserve assumed on a platform whose stack bounds cannot be queried. Deliberately
/// large relative to a default 8 MiB stack — over-reserving costs recursion
/// depth, under-reserving costs the process.
const STACK_RESERVE_FALLBACK: usize = 1024 * 1024;

/// The address of a local in the caller's frame — how far down the stack
/// execution currently is. `black_box` keeps the probe from being optimized into
/// a different frame.
fn stack_pointer() -> usize {
    let probe = 0u8;
    std::hint::black_box(&probe) as *const u8 as usize
}

/// The running thread's `(lowest address, size)` stack bounds.
///
/// Asked of pthread rather than assumed, because the three threads that run JS
/// have three different stacks: the `node` binary's own (`main.rs` reserves
/// [`crate::JS_STACK_SIZE`]), a `worker_threads` thread's, and a `cargo test`
/// harness thread's. A fixed byte budget would be wrong on two of the three.
fn stack_bounds() -> Option<(usize, usize)> {
    #[cfg(target_vendor = "apple")]
    {
        // SAFETY: both calls are pure reads of the calling thread's own
        // pthread record; neither allocates nor can fail.
        unsafe {
            let me = libc::pthread_self();
            let top = libc::pthread_get_stackaddr_np(me) as usize;
            let size = libc::pthread_get_stacksize_np(me);
            if size == 0 || top < size {
                return None;
            }
            Some((top - size, size))
        }
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `attr` is initialized by `pthread_getattr_np` before it is
        // read, only read on the success path, and destroyed on every path.
        unsafe {
            let mut attr: libc::pthread_attr_t = std::mem::zeroed();
            if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) != 0 {
                return None;
            }
            let mut low: *mut libc::c_void = std::ptr::null_mut();
            let mut size: libc::size_t = 0;
            let ok = libc::pthread_attr_getstack(&attr, &mut low, &mut size) == 0;
            libc::pthread_attr_destroy(&mut attr);
            if ok && size != 0 {
                return Some((low as usize, size));
            }
            None
        }
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    {
        None
    }
}

/// The stack address below which a further nested VM run must throw instead of
/// recursing.
///
/// Every JS call is a Rust-level recursion — `run_user_func_nt` pushes a
/// [`Frame`], then `run_chunk_on` builds a whole new `fusevm::VM` on the stack
/// and runs the body, whose own calls land back here. Unbounded JS recursion
/// therefore used to exhaust the OS stack and ABORT: `fatal runtime error:
/// stack overflow`, exit 134, which no `try`/`catch` can see. V8 throws a
/// catchable `RangeError: Maximum call stack size exceeded` instead (measured on
/// node v26.7.0: `let d=0; function f(){d++;f()}` reports depth 9901).
///
/// The floor is derived from the thread's real bounds rather than a frame count
/// because a node-js frame has no fixed size — a debug build spends ~98 KiB per
/// JS call (measured: `node -e 'function f(n){…f(n-1)}'` survived 83 on an 8 MiB
/// stack and no more), a release build far less, and a native builtin recursing
/// through a user callback spends a different amount again.
fn stack_floor() -> usize {
    let cached = STACK_FLOOR.with(|c| c.get());
    if cached != 0 {
        return cached;
    }
    let floor = match stack_bounds() {
        Some((low, size)) => low + (size / STACK_RESERVE_DIVISOR).max(STACK_RESERVE_MIN),
        None => stack_pointer().saturating_sub(STACK_RESERVE_FALLBACK),
    };
    STACK_FLOOR.with(|c| c.set(floor));
    floor
}

/// Stack given to each generator/async coroutine.
///
/// corosensei's default is 1 MiB, which at a debug build's ~98 KiB per JS call
/// left a `function*` body barely ten frames of recursion before it walked off
/// the end. The mapping is `PROT_NONE` reserved and `mprotect`ed, so the cost of
/// a larger one is address space, not resident memory — but it IS per live
/// generator, so this stays far below the entry thread's
/// [`crate::JS_STACK_SIZE`]: a program with thousands of concurrent async calls
/// has thousands of these.
const CORO_STACK_SIZE: usize = 16 * 1024 * 1024;

/// The [`stack_floor`] that applies while a coroutine on `stack` is running.
fn coro_stack_floor(stack: &impl corosensei::stack::Stack) -> usize {
    stack.limit().get() + (CORO_STACK_SIZE / STACK_RESERVE_DIVISOR).max(STACK_RESERVE_MIN)
}

/// corosensei's own `DefaultStack::default()` size, used only when the
/// [`CORO_STACK_SIZE`] reservation is refused and the coroutine therefore runs
/// on a stack whose bounds are not ours to read.
const CORO_FALLBACK_STACK_SIZE: usize = 1024 * 1024;

/// Give a coroutine whose stack bounds are unknown a floor measured from where
/// its body starts. Called once, at body entry, on the coroutine's own stack.
fn ensure_coroutine_floor() {
    if STACK_FLOOR.with(|c| c.get()) != 0 {
        return;
    }
    let budget = CORO_FALLBACK_STACK_SIZE
        - (CORO_FALLBACK_STACK_SIZE / STACK_RESERVE_DIVISOR).max(STACK_RESERVE_MIN);
    STACK_FLOOR.with(|c| c.set(stack_pointer().saturating_sub(budget)));
}

/// Install `floor` as the current stack floor, returning the previous one.
///
/// Used around a coroutine resume, which switches to a stack the thread's
/// pthread record knows nothing about. A floor of 0 means "not known" and makes
/// the next [`stack_floor`] measure again, which is the right answer for the
/// entry thread and a conservative one for a fallback coroutine stack.
fn swap_stack_floor(floor: usize) -> usize {
    STACK_FLOOR.with(|c| c.replace(floor))
}

/// Whether the native stack is too close to its floor for one more nested run.
pub fn stack_exhausted() -> bool {
    stack_pointer() <= stack_floor()
}

/// The error V8 raises when the call stack is exhausted. Catchable, and with the
/// `RangeError` constructor node uses — not a `panic!`.
pub fn stack_overflow_error() -> String {
    range_error("Maximum call stack size exceeded")
}

/// Pool key for the body of user function `def_id`.
pub fn func_key(def_id: usize) -> u64 {
    1 << 40 | def_id as u64
}

/// Pool key for one part of `try` statement `try_id`: 0 = the block, 1 = the
/// handler, 2 = the finalizer.
pub fn try_key(try_id: usize, part: u64) -> u64 {
    2 << 40 | (try_id as u64) << 2 | part
}

thread_local! {
    /// VMs that have finished a run, kept for the next one — grouped by the
    /// chunk they still hold.
    ///
    /// Every JS call, every `try` block and every generator step runs its chunk
    /// through [`run_chunk_on`], which used to build a `fusevm::VM` from
    /// scratch: three `Vec` allocations, 70 `register_builtin` writes, an `Arc`
    /// for the numeric hook, and the JIT enable — per call. `fib(27)` makes
    /// 400k calls, so it built 400k VMs to run 23 ops each.
    ///
    /// Worse, the caller had to hand over an OWNED `Chunk`, so every call also
    /// deep-copied the function's whole compiled body: six `Vec`s, a `String`,
    /// and `sub_chunks` recursively. Keying the pool by chunk means a repeated
    /// call takes back the VM that already holds that body and copies nothing:
    /// `VM::reset` is handed the chunk the VM was already carrying.
    ///
    /// `VM::reset` keeps the builtin table, the hooks and the JIT setting, so a
    /// recycled VM needs none of that again. Each key holds a stack of VMs, and
    /// a nested (or recursive) call takes the next one, so a key grows to the
    /// deepest simultaneous entry into that function and no further.
    static VM_POOL: RefCell<rustc_hash::FxHashMap<u64, Vec<VM>>> =
        RefCell::new(rustc_hash::FxHashMap::default());
}

/// An idle VM filed under `key`, if any.
fn take_pooled(key: u64) -> Option<VM> {
    VM_POOL.with(|p| p.borrow_mut().get_mut(&key).and_then(|v| v.pop()))
}

/// File a finished VM under `key` for the next run to take.
fn put_pooled(key: u64, vm: VM) {
    VM_POOL.with(|p| p.borrow_mut().entry(key).or_default().push(vm));
}

/// Take a VM ready to run `chunk` — recycled if one is idle, otherwise built
/// and fitted with the builtins and hooks a fresh VM needs.
fn acquire_vm(chunk: Chunk) -> VM {
    if let Some(mut vm) = take_pooled(0) {
        vm.reset(chunk);
        return vm;
    }
    let mut vm = VM::new(chunk);
    crate::builtins::install(&mut vm);
    vm.set_numeric_hook(std::sync::Arc::new(|op, a, b| {
        crate::builtins::numeric_hook(op, a, b)
    }));
    // Under `--dap` the tracing JIT would compile hot loops and skip the
    // per-statement `DBG_LINE` markers, so debug runs stay on the pure
    // interpreter. The `DBG_LINE` builtin fires the debugger line hook; the
    // extension seam mirrors pythonrs should the marker emission ever switch.
    // The mode is fixed before the first chunk runs, so a pooled VM can never
    // come back wearing the wrong one.
    if DEBUG_MODE.with(|d| d.get()) {
        vm.set_extension_handler(Box::new(|vm, id, _| {
            crate::dap::on_ext(vm, id);
        }));
    } else {
        vm.enable_tracing_jit();
    }
    vm
}

/// Register every node-js builtin + the numeric hook on a VM, then run it.
///
/// For a chunk that runs once — a module body, an `eval` — there is nothing to
/// key a pool by, so this resets a spare VM with the caller's chunk. Anything
/// that runs repeatedly (a function body, a `try` block) goes through
/// [`run_chunk_keyed`] instead and never copies its chunk twice.
pub fn run_chunk_on(chunk: Chunk) -> Result<Value, String> {
    // Checked before the `VM` is built: `VM::new` + `install` are themselves
    // several KiB of frame, so a check after them could already have overflowed.
    if stack_exhausted() {
        return Err(stack_overflow_error());
    }
    finish_run(0, acquire_vm(chunk))
}

/// Run the chunk filed under `key`, building it with `make` only if no VM is
/// already holding it. A recycled VM re-runs the chunk it kept, so a repeated
/// call copies no bytecode at all.
pub fn run_chunk_keyed(key: u64, make: impl FnOnce() -> Chunk) -> Result<Value, String> {
    if stack_exhausted() {
        return Err(stack_overflow_error());
    }
    let vm = match take_pooled(key) {
        Some(mut vm) => {
            // Hand the VM back the chunk it is already carrying: `reset` takes
            // an owned `Chunk`, and this is the one place where the owned chunk
            // costs nothing.
            let held = std::mem::take(&mut vm.chunk);
            vm.reset(held);
            vm
        }
        None => acquire_vm(make()),
    };
    finish_run(key, vm)
}

/// Run a prepared VM to completion and file it back under `key`.
fn finish_run(key: u64, mut vm: VM) -> Result<Value, String> {
    let outcome = vm.run();
    let result = match outcome {
        _ if with_host(|h| h.error.is_some()) => {
            Err(with_host(|h| h.take_error()).expect("just checked"))
        }
        VMResult::Ok(v) => Ok(v),
        VMResult::Halted => Ok(vm.stack.last().cloned().unwrap_or(Value::Undef)),
        VMResult::Error(e) => Err(e),
    };
    put_pooled(key, vm);
    result
}

/// Run `chunk` in the GLOBAL scope instead of the caller's.
///
/// `run_chunk_on` executes on whatever frame is current, so a nested run sees —
/// and can shadow — the *calling function's* locals. That is right for a direct
/// `eval`, and wrong for every other runtime-source construct: a `new Function`
/// body, an indirect `eval` and `vm.runInThisContext` are all specified to run
/// in the global scope (ECMA-262 19.2.1.1 `PerformEval` with a null
/// `strictCaller`/`direct` pair; `FunctionBody` is instantiated with the *global*
/// environment, 20.2.1.1.1 step 26). Measured against node v26.7.0,
/// `function outer(){ let loc = 42; return vm.runInThisContext('typeof loc'); }`
/// is `"undefined"` there and was `"number"` here.
///
/// A `var` the chunk itself declares lands in the top-level scope and persists,
/// so successive `vm.runInThisContext` calls share it.
pub fn run_chunk_in_global_scope(chunk: Chunk) -> Result<Value, String> {
    // An INDIRECT eval really is global code (19.2.1.1 step 6): its `var`s bind
    // to the global object, not to the entry module's wrapper scope. The flag
    // that keeps the entry script's own `var`s out of the globals map has to be
    // lifted for the duration, or `(0, eval)('var g = 1')` stopped reaching
    // `globalThis.g`.
    let prev_scope = with_host(|h| std::mem::take(&mut h.module_scope));
    let out = run_chunk_in_global_scope_inner(chunk, false);
    with_host(|h| h.module_scope = prev_scope);
    out
}

/// [`run_chunk_in_global_scope`] for an INDIRECT eval, whose `let`, `const`
/// and `class` live in a fresh declarative environment under the global one
/// (19.2.1.1 `PerformEval` step 16) and die with it, while its `var`s still
/// bind globally. A script (`vm.runInThisContext`) shares the global lexical
/// scope instead.
pub fn run_chunk_in_eval_scope(chunk: Chunk) -> Result<Value, String> {
    let prev_scope = with_host(|h| std::mem::take(&mut h.module_scope));
    let out = run_chunk_in_global_scope_inner(chunk, true);
    with_host(|h| h.module_scope = prev_scope);
    out
}

fn run_chunk_in_global_scope_inner(chunk: Chunk, own_lexical: bool) -> Result<Value, String> {
    let global_env = with_host(|h| h.global_env.clone());
    with_host(|h| {
        h.settle_op_pos();
        h.frames.push(Frame {
            env: global_env.clone(),
            base_env: global_env,
            this_obj: None,
            new_target: None,
            home_class: None,
            home_static: false,
            home_object: None,
            strict: false,
            line: 0,
            pos: 0,
            arrow: false,
            owner: None,
            is_module: true,
            this_state: ThisState::Plain,
        });
        if own_lexical {
            h.push_scope();
        }
    });
    let r = run_chunk_on(chunk);
    with_host(|h| {
        h.frames.pop();
        clear_op_pos();
    });
    r
}

/// Run the top-level program chunk, then drain the event loop (microtasks +
/// timers) until quiescent — matching Node, which keeps the process alive while
/// pending async work remains.
///
/// `file` says the program is a CommonJS entry file, which node runs inside a
/// wrapper function; any other entry point is a Script, run in global scope.
pub fn run_main(chunk: Chunk, file: bool) -> Result<Value, String> {
    with_host(|h| {
        h.module_scope = file;
        if file {
            let env = child_env(h.global_env.clone());
            if let Some(f) = h.frames.last_mut() {
                f.base_env = env.clone();
                f.env = env;
            }
        }
    });
    let mut r = run_chunk_on(chunk);
    with_host(|h| {
        h.signal = None;
        h.module_frame_done = true;
    });
    if let Err(e) = &r {
        if recover_uncaught(e, "uncaughtException")? {
            r = Ok(Value::Undef);
        }
    }
    if r.is_ok() {
        // A callback that throws ends this drain; a handled exception resumes
        // it where it stopped, as node's loop carries on after
        // `process._fatalException` reports the error handled.
        while let Err(e) = run_event_loop() {
            if !recover_uncaught(&e, "uncaughtException")? {
                return Err(e);
            }
        }
        finish_process_events()?;
    }
    r
}

/// The value an exception that reached the top of the stack carries: the
/// thrown value, or an `Error` built from an internal error string.
fn uncaught_value(msg: &str) -> Value {
    with_host(|h| h.exc.take())
        .unwrap_or_else(|| with_host(|h| crate::builtins::synth_error(h, msg)))
}

/// What node writes to stderr for the exception `msg` that is ending the
/// process — `ReportFatalException` (`src/node_errors.cc`), fed by
/// `fatalExceptionStackEnhancers` (`lib/internal/errors.js`):
///
/// - an object (an `Error` or anything else) prints the source arrow — the
///   `file:line` header, the source line and a `^` under the raise, then a
///   blank line — followed by `util.inspect(err, { customInspect: false,
///   depth: 5 })`, which for an error is its `stack` plus any own properties;
/// - a primitive prints a blank line, the arrow, the value, and the
///   `--trace-uncaught` hint (`AppendExceptionLine` writes the arrow itself
///   for a non-error);
/// - both end with a blank line and `Node.js <version>`.
///
/// The arrow points where the exception was thrown, except for an unhandled
/// rejection, whose error has no throw site and is shown where it was created.
/// node colours the inspected error when stderr is a terminal; this runtime's
/// `util.inspect` has no colours, so it never does.
pub fn fatal_report(msg: &str) -> String {
    let value = uncaught_value(msg);
    let (is_object, is_error, pos, end) = with_host(|h| {
        let is_object = matches!(h.type_of(&value), "object" | "function") && !h.is_null(&value);
        let is_error = crate::builtins::has_error_data(h, &value);
        let (pos, end) = if h.fatal_from_promise {
            match lookup_chain(h, &value, "@@pos") {
                Some(Value::Int(p)) => (p as u32, 0),
                _ => (0, 0),
            }
        } else {
            h.throw_site
                .as_ref()
                .filter(|s| s.msg == msg)
                .map_or((0, 0), |s| (s.pos, s.end))
        };
        (is_object, is_error, pos, end)
    });
    let arrow = with_host(|h| source_arrow_span(h, pos, end));
    // `AppendExceptionLine` keeps the arrow on the error for the report to
    // print only for a native error, or for anything thrown by `[eval]` /
    // `[stdin]` source (which node runs through `vm`); otherwise it writes
    // the arrow to stderr itself, behind a blank line, and the report follows
    // with no separating line.
    let arrow_on_error = is_error
        || with_host(|h| {
            h.source_location(pos)
                .is_some_and(|l| l.name.starts_with('['))
        });
    let mut out = String::new();
    if is_object {
        let shown = with_host(|h| {
            let mut opts: IndexMap<String, Value> = IndexMap::new();
            opts.insert("customInspect".into(), Value::Bool(false));
            opts.insert("depth".into(), Value::Int(5));
            h.new_object(opts)
        });
        let mut trace = match crate::stdlib::util::call("inspect", &[value.clone(), shown]) {
            Some(Ok(s)) => with_host(|h| h.str_of(&s)),
            _ => with_host(|h| h.str_of(&value)),
        };
        // `inspect` brackets an error whose stack has no frames
        // (`[SyntaxError: …]`). node's always has some — its own loader's,
        // which this runtime leaves out — so the header prints bare there.
        if is_error && trace.starts_with('[') {
            let stack = crate::builtins::get_property(&value, "stack")
                .ok()
                .map(|s| with_host(|h| h.str_of(&s)));
            if let Some(stack) = stack.filter(|s| !s.contains("\n    at ")) {
                if trace.strip_prefix('[').and_then(|t| t.strip_suffix(']')) == Some(stack.as_str())
                {
                    trace = stack;
                }
            }
        }
        match arrow {
            Some(a) if arrow_on_error => {
                out.push_str(&a);
                out.push('\n');
            }
            Some(a) => {
                out.push('\n');
                out.push_str(&a);
            }
            None => {}
        }
        out.push_str(&trace);
        out.push('\n');
    } else {
        if let Some(a) = arrow {
            out.push('\n');
            out.push_str(&a);
        }
        out.push_str(&with_host(|h| h.str_of(&value)));
        out.push('\n');
        let argv0 = std::env::args().next().unwrap_or_default();
        let exe = std::path::Path::new(&argv0)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("node")
            .to_string();
        out.push_str(&format!(
            "(Use `{exe} --trace-uncaught ...` to show where the exception was thrown)\n"
        ));
    }
    out.push_str(&format!(
        "\nNode.js {}\n",
        crate::stdlib::process::NODE_VERSION
    ));
    out
}

/// Record that `src`, which node names `origin`, failed to parse with `msg`
/// at script-relative position `pos` (from `parser::take_error_pos`): the
/// text joins the source address space so the SyntaxError's report can show
/// node's arrow under the offending token.
///
/// The end of the underlined span comes from `parser::take_error_end`.
pub fn note_syntax_error(src: &str, origin: ScriptOrigin, msg: &str, pos: u32) {
    let end = crate::parser::take_error_end();
    if pos == 0 {
        return;
    }
    with_host(|h| {
        let script = h.scripts.len() as u32;
        h.scripts.push(src.into());
        let base = h.register_source(script, origin);
        let frames = Some(h.stack_frames());
        h.throw_site = Some(ThrowSite {
            msg: msg.to_string(),
            pos: base + pos - 1,
            end: if end >= pos { base + end - 1 } else { 0 },
            depth: h.stack_depth(),
            frames,
        });
    });
}

/// Run `f` — the `exit` listeners of a dying process — without letting it
/// disturb the exception [`fatal_report`] then describes: node emits `exit`
/// inside `process._fatalException` and prints the report after it returns,
/// and a listener that throws and catches would otherwise replace the record.
pub fn preserving_fatal_state<R>(f: impl FnOnce() -> R) -> R {
    let saved = with_host(|h| (h.exc.clone(), h.throw_site.clone(), h.fatal_from_promise));
    let r = f();
    with_host(|h| (h.exc, h.throw_site, h.fatal_from_promise) = saved);
    r
}

/// node's source arrow for position `pos` (`GetErrorSource`,
/// `src/node_errors.cc`): `file:line`, the source line, and a caret line that
/// copies the line's tabs and puts one `^` under the column — V8 reports a
/// raise as the one-character range `[pos, pos + 1)`.
pub fn source_arrow(h: &JsHost, pos: u32) -> Option<String> {
    source_arrow_span(h, pos, 0)
}

/// [`source_arrow`] for the range `[pos, end)`: one `^` per column, none for
/// an empty range (the end of the input), and no caret line at all for a
/// range that runs past the end of its line, as `GetErrorSource` prints it.
/// An `end` of 0 is the one-character range.
pub fn source_arrow_span(h: &JsHost, pos: u32, end: u32) -> Option<String> {
    let l = h.source_location(pos).filter(|l| !l.internal)?;
    let head = format!("{}:{}\n{}\n", l.name, l.line, l.source_line);
    let end_col = match h.source_location(end) {
        _ if end == 0 || end < pos => l.col + 1,
        Some(e) if e.line == l.line => e.col,
        _ => return Some(head),
    };
    let mut caret: String = l
        .source_line
        .chars()
        .take(l.col as usize - 1)
        .map(|c| if c == '\t' { '\t' } else { ' ' })
        .collect();
    for _ in l.col..end_col {
        caret.push('^');
    }
    Some(format!("{head}{caret}\n"))
}

/// Offer an uncaught exception to `process.on('uncaughtException')`; `Ok(true)`
/// means a listener took it and the program carries on.
fn recover_uncaught(msg: &str, origin: &str) -> Result<bool, String> {
    let has_listeners = with_host(|h| {
        h.has_process_listeners("uncaughtException")
            || h.has_process_listeners("uncaughtExceptionMonitor")
    });
    if !has_listeners {
        return Ok(false);
    }
    let err = uncaught_value(msg);
    let handled = deliver_uncaught(&err, origin)?;
    if !handled {
        // Unhandled after all (only a monitor was listening): put the value
        // back so the fatal report prints the thrown value.
        with_host(|h| h.exc = Some(err));
    }
    Ok(handled)
}

/// Node's `process._fatalException`: every `uncaughtExceptionMonitor` listener
/// sees `(err, origin)` first, then — if any `uncaughtException` listener
/// exists — each of those is called and the exception counts as handled.
/// A listener that throws is fatal with status 7.
fn deliver_uncaught(err: &Value, origin: &str) -> Result<bool, String> {
    let origin = with_host(|h| h.new_str(origin));
    for f in with_host(|h| h.take_process_listeners("uncaughtExceptionMonitor")) {
        invoke(&f, vec![err.clone(), origin.clone()], None)?;
    }
    let listeners = with_host(|h| h.take_process_listeners("uncaughtException"));
    if listeners.is_empty() {
        return Ok(false);
    }
    for f in listeners {
        if let Err(e) = invoke(&f, vec![err.clone(), origin.clone()], None) {
            with_host(|h| h.fatal_handler_failed = true);
            return Err(e);
        }
    }
    Ok(true)
}

/// The shutdown sequence Node runs once the loop has drained on its own: fire
/// `beforeExit` (which MAY schedule more work, in which case the loop runs
/// again and `beforeExit` fires again), then fire `exit` exactly once.
///
/// Neither event fired at all before this existed, so `process.on('exit', …)`
/// was a registration with no delivery — a listener whose body printed was
/// silently dropped, and one that set `process.exitCode` could not affect the
/// status. Measured on node v26.7.0,
/// `process.on('exit', c => console.log('exit', c))` prints `exit 0`.
///
/// An explicit `process.exit()` never reaches here (it leaves the process from
/// inside the builtin), and neither does an uncaught exception — matching
/// Node, where `beforeExit` is skipped on both paths.
fn finish_process_events() -> Result<(), String> {
    // Bounded: a `beforeExit` listener that re-arms work every time would spin
    // forever, exactly as it does in Node, but a runaway here would hang a
    // parity run with no output, so it is capped and then treated as drained.
    for _ in 0..1000 {
        let code = with_host(|h| h.exit_code).unwrap_or(0);
        if !crate::stdlib::process::emit_before_exit(code)? {
            break;
        }
        let more = with_host(|h| h.loop_alive());
        if !more {
            break;
        }
        run_event_loop()?;
    }
    crate::esm::settle_unfinished_entry()?;
    let code = with_host(|h| h.exit_code).unwrap_or(0);
    crate::stdlib::process::emit_exit_event(code)
}

// ── formatting ───────────────────────────────────────────────────────────────

/// Format a JS number exactly as `Number.prototype.toString` does for the common
/// range (no exponential-notation threshold handling for very large/small).
pub fn fmt_number(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if f == 0.0 {
        // Covers -0.0 too: (-0).toString() === "0".
        return "0".into();
    }
    if f < 0.0 {
        return format!("-{}", js_number_repr(-f));
    }
    js_number_repr(f)
}

/// If `k` is an array-index property key, return its numeric value. Per
/// ECMAScript, a String property key `P` is an array index iff
/// `ToString(ToUint32(P)) === P` and `ToUint32(P) !== 2^32 - 1` — i.e. a
/// canonical decimal (no leading zeros, no sign) in the range `0..=2^32-2`.
pub fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() {
        return None;
    }
    if k == "0" {
        return Some(0);
    }
    // A leading '0' (other than the lone "0" above) is non-canonical.
    if k.as_bytes()[0] == b'0' {
        return None;
    }
    if !k.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match k.parse::<u64>() {
        // Array index must be < 2^32-1; u32::MAX == 2^32-1 is excluded.
        Ok(n) if n < u32::MAX as u64 => Some(n as u32),
        _ => None,
    }
}

/// Compare two own-property keys for `OrdinaryOwnPropertyKeys` enumeration order:
/// integer-index keys sort ascending-numeric and precede all string keys; two
/// non-index keys compare `Equal` so a *stable* sort leaves them in insertion
/// order. (Symbols are stored as `@@…`/`#…` string keys and are non-index, so
/// they also fall into the stable-insertion-order tail.)
pub fn key_order_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (array_index(a), array_index(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Reorder an object's own-property map into `OrdinaryOwnPropertyKeys` order in
/// place: array-index keys ascending first, then the remaining keys in their
/// existing (insertion) order. A no-op unless at least one index key is present,
/// so the overwhelmingly common all-string-key object keeps its exact order and
/// pays nothing. `IndexMap::sort_by` is a stable sort.
pub fn canonicalize_own_keys(props: &mut IndexMap<String, Value>) {
    if props.keys().any(|k| array_index(k).is_some()) {
        props.sort_by(|ak, _, bk, _| key_order_cmp(ak, bk));
    }
}

/// The shortest round-trip decimal digits of a positive finite `a` and its
/// decimal exponent: `a == d1.d2…dk × 10^e` with `d1 != 0`.
///
/// Rust's `{:e}` yields the shortest digit string closest to `a`, but on an
/// exact tie between two equally close candidates it rounds UP, where
/// ECMA-262 Number::toString (and V8's bignum-dtoa) take the EVEN last digit:
/// `25577030267034.8125` prints `25577030267034.812` in node. A tie needs the
/// value to sit exactly halfway, i.e. to terminate one digit past the shortest
/// form with a `5`, so it is detected with an exact expansion, and only for
/// 16+ digit results (the only ones whose rounding interval can hold two
/// candidates).
pub fn shortest_digits(a: f64) -> (String, i32) {
    let sci = format!("{a:e}");
    let (mant, exp_str) = sci.split_once('e').expect("LowerExp always has 'e'");
    let e: i32 = exp_str.parse().expect("LowerExp exponent is an integer");
    let mut s: String = mant.chars().filter(|c| *c != '.').collect();
    let k = s.len();
    let last = s.as_bytes()[k - 1];
    if k >= 16 && last % 2 == 1 && is_exact_midpoint(a, k, e) {
        let lower = format!("{}{}", &s[..k - 1], (last - 1) as char);
        let reparsed: f64 = format!("{lower}e{}", e - (k as i32 - 1))
            .parse()
            .unwrap_or(f64::NAN);
        if reparsed == a {
            s = lower;
        }
    }
    (s, e)
}

/// True when `a` is exactly `k + 1` significant digits long ending in `5`,
/// i.e. it lies exactly halfway between two `k`-digit decimals.
fn is_exact_midpoint(a: f64, k: usize, e: i32) -> bool {
    let exact = format!("{a:.1100e}");
    let (mant, exp_str) = exact.split_once('e').expect("LowerExp always has 'e'");
    if exp_str.parse::<i32>().ok() != Some(e) {
        return false;
    }
    let digits: Vec<u8> = mant.bytes().filter(u8::is_ascii_digit).collect();
    digits.get(k) == Some(&b'5') && digits[k + 1..].iter().all(|&d| d == b'0')
}

/// ECMAScript `Number::toString` layout for a positive, finite, nonzero value.
///
/// Rust's `Display`/`LowerExp` give the shortest round-trip decimal digits, but
/// NOT JavaScript's exponential-vs-fixed threshold: Rust prints `1e21` as
/// `1000000000000000000000` and `1e-7` as `0.0000001`, whereas JS prints `1e+21`
/// and `1e-7`. So we take the shortest digits from `{:e}` and re-lay them out per
/// the spec (steps 5–10 of Number::toString): `k` significant digits `s` with
/// decimal exponent `n` (value = s × 10^(n−k)); exponential form only when
/// `n > 21` or `n ≤ -6`.
fn js_number_repr(a: f64) -> String {
    let (s, e) = shortest_digits(a);
    let k = s.len() as i32; // number of significant digits
    let n = e + 1; // value = s × 10^(n−k), 10^(k−1) ≤ s < 10^k

    if k <= n && n <= 21 {
        // Integer with trailing zeros: all digits, then n−k zeros.
        let mut out = s;
        out.push_str(&"0".repeat((n - k) as usize));
        out
    } else if 0 < n && n <= 21 {
        // Decimal point inside the digit run: n digits, '.', the rest.
        format!("{}.{}", &s[..n as usize], &s[n as usize..])
    } else if -6 < n && n <= 0 {
        // Leading "0." then (−n) zeros then all digits.
        format!("0.{}{}", "0".repeat((-n) as usize), s)
    } else {
        // Exponential form. Exponent digit is n−1, always signed.
        let exp = n - 1;
        let sign = if exp >= 0 { '+' } else { '-' };
        let mag = exp.abs();
        if k == 1 {
            format!("{s}e{sign}{mag}")
        } else {
            format!("{}.{}e{sign}{mag}", &s[..1], &s[1..])
        }
    }
}

impl JsHost {
    /// The `typeof` string for `v`.
    pub fn type_of(&self, v: &Value) -> &'static str {
        match v {
            Value::Undef => "undefined",
            Value::Bool(_) => "boolean",
            Value::Int(_) | Value::Float(_) => "number",
            Value::Str(_) => "string",
            Value::Obj(_) => match self.get(v) {
                Some(JsObj::Str(_)) => "string",
                // 10.5's `[[Call]]` slot exists on a proxy exactly when its
                // target is callable, so `typeof` classifies by the target —
                // `typeof new Proxy(function(){}, {})` is `'function'`. The walk
                // is bounded: a proxy of a proxy defers again.
                Some(JsObj::Proxy { target, .. }) => {
                    let mut cur = target;
                    for _ in 0..100 {
                        match self.get(cur) {
                            Some(JsObj::Proxy { target: t, .. }) => cur = t,
                            _ => break,
                        }
                    }
                    if is_callable(self, cur) {
                        "function"
                    } else {
                        "object"
                    }
                }
                Some(JsObj::Func(_))
                | Some(JsObj::BoundMethod { .. })
                | Some(JsObj::BoundFunc { .. })
                | Some(JsObj::Class(_)) => "function",
                // A Builtin is a callable (`Array`, `parseInt`, `Math.floor`) —
                // `typeof === "function"` — EXCEPT the non-callable namespace
                // objects (`Math`, `JSON`, `require('fs')`, …) which are "object".
                Some(JsObj::Builtin(n)) => {
                    if builtin_is_callable(n) {
                        "function"
                    } else {
                        "object"
                    }
                }
                Some(JsObj::Symbol { .. }) => "symbol",
                Some(JsObj::BigInt(_)) => "bigint",
                _ => "object", // arrays, objects, null, Map/Set, generators
            },
            _ => "object",
        }
    }

    /// JS truthiness: false / 0 / -0 / NaN / "" / null / undefined are falsy.
    pub fn truthy(&self, v: &Value) -> bool {
        match v {
            Value::Undef => false,
            Value::Bool(b) => *b,
            Value::Int(n) => *n != 0,
            Value::Float(f) => *f != 0.0 && !f.is_nan(),
            Value::Str(s) => !s.is_empty(),
            Value::Obj(_) => match self.get(v) {
                Some(JsObj::Str(s)) => !s.is_empty(),
                Some(JsObj::Null) => false,
                Some(JsObj::BigInt(b)) => !num_traits::Zero::is_zero(b),
                _ => true, // arrays, objects, functions
            },
            _ => true,
        }
    }

    /// Coerce to a number (`ToNumber`): the arithmetic-context conversion.
    pub fn to_number(&self, v: &Value) -> f64 {
        match v {
            Value::Undef => f64::NAN,
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Value::Int(n) => *n as f64,
            Value::Float(f) => *f,
            Value::Str(s) => str_to_number(s),
            Value::Obj(_) => match self.get(v) {
                Some(JsObj::Str(s)) => str_to_number(s),
                Some(JsObj::Null) => 0.0,
                Some(JsObj::BigInt(b)) => bigint_to_f64(b),
                Some(JsObj::Array(items)) => {
                    // [] -> 0, [x] -> ToNumber(x), else NaN.
                    if items.is_empty() {
                        0.0
                    } else if items.len() == 1 {
                        self.to_number(&items[0])
                    } else {
                        f64::NAN
                    }
                }
                _ => f64::NAN,
            },
            _ => f64::NAN,
        }
    }

    /// `String(v)` — the string-coercion form (raw, unquoted).
    pub fn str_of(&self, v: &Value) -> String {
        match v {
            Value::Undef => "undefined".into(),
            Value::Bool(b) => if *b { "true" } else { "false" }.into(),
            Value::Int(n) => n.to_string(),
            Value::Float(f) => fmt_number(*f),
            Value::Str(s) => (**s).clone(),
            Value::Obj(_) => match self.get(v) {
                Some(JsObj::Str(s)) => s.clone(),
                Some(JsObj::Null) => "null".into(),
                Some(JsObj::BigInt(b)) => b.to_string(),
                Some(JsObj::RegExp(r)) => format!("/{}/{}", r.source, r.flags),
                Some(JsObj::Array(items)) => {
                    // Array.prototype.toString: comma-join, null/undefined -> "".
                    // Guarded by the JoinStack (see `join_stack_push`) so a
                    // self-referential array yields "" instead of recursing until
                    // the native stack aborts the process.
                    if !join_stack_push(v) {
                        return String::new();
                    }
                    let parts: Vec<String> = items
                        .iter()
                        .map(|x| match x {
                            Value::Undef => String::new(),
                            _ if self.is_null(x) => String::new(),
                            _ => self.str_of(x),
                        })
                        .collect();
                    join_stack_pop();
                    parts.join(",")
                }
                Some(JsObj::Object(props)) => {
                    // A native `Buffer` stringifies to its decoded (utf-8)
                    // contents, matching `buf.toString()` — needed for `'' + buf`,
                    // template interpolation, and `data += chunk` (the pattern
                    // Express/body-parser use to read a request body).
                    if props.get("@@native").map(|t| self.str_of(t)).as_deref() == Some("Buffer") {
                        let bytes = crate::stdlib::buffer::window_bytes_h(self, props);
                        String::from_utf8_lossy(&bytes).into_owned()
                    } else if let Some(s) = self.error_to_string(v) {
                        s
                    } else {
                        "[object Object]".into()
                    }
                }
                Some(JsObj::Func(f)) => {
                    // A function built from runtime source (`new Function`,
                    // `vm.compileFunction`) retains the exact text V8 synthesizes
                    // for it, so `Function.prototype.toString` reports what Node
                    // reports. Every other function slices its span out of the
                    // script it was parsed from; only one whose program kept no
                    // text (an AOT image, a `rust { }` desugared file) falls back
                    // to the placeholder.
                    if let Some(src) = self.fn_prop(v, "@@source") {
                        return self.str_of(&src);
                    }
                    if let Some(text) = self.func_source(f.def_id) {
                        return text.to_string();
                    }
                    let name = self
                        .funcs
                        .get(f.def_id)
                        .map(|d| d.name.clone())
                        .unwrap_or_default();
                    format!("function {name}() {{ [code] }}")
                }
                // The native-code form names the FUNCTION, not its key:
                // `String(Math.max)` is `function max() { [native code] }`.
                Some(JsObj::Builtin(n)) => {
                    // The `console` methods are the exception node itself makes:
                    // each is a wrapper, so `String(console.log)` is the
                    // ANONYMOUS native-code form even though `console.log.name`
                    // is `log`. Measured on v26.8.1.
                    if n.starts_with("console.") {
                        "function () { [native code] }".into()
                    } else if let Some(accessor) = crate::builtins::proto_getter_name(n) {
                        // An accessor half names itself `get size` / `set
                        // arguments`, which `builtin_name` cannot build because
                        // it returns a borrowed `&str`.
                        format!("function {accessor}() {{ [native code] }}")
                    } else {
                        format!(
                            "function {}() {{ [native code] }}",
                            crate::builtins::builtin_name(n)
                        )
                    }
                }
                // A method read off an instance names itself the same way the
                // prototype method it resolves to does: `String([].slice)` is
                // `function slice() { [native code] }`.
                Some(JsObj::BoundMethod { name, .. }) => {
                    format!("function {name}() {{ [native code] }}")
                }
                Some(JsObj::BoundFunc { .. }) => "function () { [native code] }".into(),
                // `Function.prototype.toString` refuses to expose a proxy's
                // target: V8 reports the native-code form for a proxy of ANY
                // callable, so `String(new Proxy(function f(){}, {}))` is
                // `function () { [native code] }`, not `f`'s source.
                Some(JsObj::Proxy { .. }) if is_callable(self, v) => {
                    "function () { [native code] }".into()
                }
                Some(JsObj::Class(c)) => match c.source_def.and_then(|d| self.func_source(d)) {
                    Some(text) => text.to_string(),
                    None => format!("class {} {{ }}", c.name),
                },
                Some(JsObj::Symbol { desc, .. }) => {
                    // `String(sym)` is allowed (unlike implicit coercion) and yields
                    // `Symbol(desc)`.
                    match desc {
                        Some(d) => format!("Symbol({d})"),
                        None => "Symbol()".into(),
                    }
                }
                _ => "[object Object]".into(),
            },
            _ => "[object Object]".into(),
        }
    }

    /// The `Symbol.toStringTag` string `util.inspect` renders as a `[Tag]`
    /// prefix. V8 suppresses the tag when it is an OWN ENUMERABLE property,
    /// because it is then already listed as a `Symbol(Symbol.toStringTag): …`
    /// entry and showing it twice would be wrong.
    ///
    /// Only a DATA property is seen. A tag supplied by a prototype getter
    /// (`class C { get [Symbol.toStringTag]() { … } }`) would need a JS call,
    /// which cannot run under the host borrow `inspect` holds — such an object
    /// prints without the prefix.
    /// `[String: 'ab']` / `[Number: 1]` / `[Boolean: false]` — how node renders
    /// a primitive wrapper, distinguishing it from the bare primitive.
    fn inspect_wrapper(&self, v: &Value, indent: usize, st: &mut InspectCycles) -> Option<String> {
        let prim = match self.get(v) {
            Some(JsObj::Object(p)) => p.get("@@primitive").cloned()?,
            _ => return None,
        };
        let ctor = match &prim {
            Value::Bool(_) => "Boolean",
            Value::Int(_) | Value::Float(_) => "Number",
            // BigInt and Symbol primitives live on the heap; their boxes are
            // `[BigInt: 1n]` and `[Symbol: Symbol(s)]`.
            _ => match self.get(&prim) {
                Some(JsObj::BigInt(_)) => "BigInt",
                Some(JsObj::Symbol { .. }) => "Symbol",
                _ => "String",
            },
        };
        // node's `getBoxedBase`: a subclass is named in parentheses.
        let sub = match self.ctor_name(v) {
            n if n.is_empty() || n == ctor => String::new(),
            n => format!(" ({n})"),
        };
        let head = format!("[{ctor}{sub}: {}]", self.inspect_lvl(&prim, indent, st));
        let parts = self.own_prop_parts(v, indent, st);
        Some(self.render_based(&parts, &head, indent, st))
    }

    /// The `key: value` parts for the own enumerable properties of a value whose
    /// contents are internal slots, string keys before symbols: `m.x = 5` on a
    /// Map prints `Map(1) { 'k' => 1, x: 5 }`.
    fn own_prop_parts(&self, v: &Value, indent: usize, st: &mut InspectCycles) -> Vec<String> {
        // The indexed contents of a String wrapper or a byte view are its value,
        // not extras.
        let indexed = match self.get(v) {
            Some(JsObj::Object(p)) => match p.get("@@primitive") {
                Some(prim) => self.str_of(prim).chars().count(),
                None => crate::stdlib::typedarray::elems_display(self, v).len(),
            },
            Some(JsObj::Array(items)) => items.len(),
            _ => 0,
        };
        let names = self
            .own_enum_key_names(v)
            .into_iter()
            .filter(|k| !array_index(k).is_some_and(|i| (i as usize) < indexed))
            .map(|k| (fmt_key(&k), k));
        let symbols = self
            .own_enum_symbol_names(v)
            .into_iter()
            .filter_map(|k| Some((self.inspect(&self.symbol_of_key(&k)?), k)));
        names
            .chain(symbols)
            .map(|(shown, k)| match self.accessor_label(v, &k) {
                Some(label) => format!("{shown}: [{label}]"),
                None => {
                    let val = match self.get(v) {
                        Some(JsObj::Object(p)) => p.get(&k).cloned(),
                        _ => self.fn_prop(v, &k),
                    };
                    let val = self.inspect_lvl(&val.unwrap_or(Value::Undef), indent + 2, st);
                    format!("{shown}: {val}")
                }
            })
            .collect()
    }

    /// The own enumerable symbol keys of `v`, in their internal spelling.
    fn own_enum_symbol_names(&self, v: &Value) -> Vec<String> {
        let keys = match self.get(v) {
            Some(JsObj::Object(p)) => p.keys().cloned().collect(),
            _ => self.fn_prop_keys(v),
        };
        keys.iter()
            // An accessor holds its place in the order under a marker.
            .map(|k| k.strip_prefix(ORD_MARKER).unwrap_or(k))
            .filter(|k| is_symbol_key(k) && self.prop_attrs(v, k).enumerable)
            .map(str::to_string)
            .collect()
    }

    /// node's `getPrefix` for a Date or RegExp, whose literal form needs no
    /// name: the constructor is shown only for an instance of a subclass.
    fn literal_prefix(&self, v: &Value, builtin: &str) -> String {
        match self.ctor_name(v) {
            n if n.is_empty() || n == builtin => String::new(),
            n => format!("{n} "),
        }
    }

    fn inspect_tag(&self, v: &Value) -> Option<String> {
        let own = matches!(self.get(v), Some(JsObj::Object(p)) if p.contains_key("@@toStringTag"));
        if own && self.prop_attrs(v, "@@toStringTag").enumerable {
            return None;
        }
        let t = lookup_chain(self, v, "@@toStringTag")?;
        self.as_str(&t)
    }

    /// `console.log`-style rendering of a top-level argument: bare strings print
    /// raw; everything else uses `inspect`.
    pub fn console_format(&self, v: &Value) -> String {
        match v {
            Value::Str(_) => self.str_of(v),
            Value::Obj(_) if matches!(self.get(v), Some(JsObj::Str(_))) => self.str_of(v),
            _ => self.inspect(v),
        }
    }

    /// `util.inspect`-style rendering (nested; strings quoted).
    pub fn inspect(&self, v: &Value) -> String {
        self.inspect_lvl(v, 0, &mut InspectCycles::default())
    }

    /// `util.inspect` at a given indentation level, with the cycle guard applied
    /// around the object cases.
    ///
    /// A value already being rendered further up the chain is a CYCLE, and Node
    /// marks both ends of it: the back-edge prints `[Circular *N]` and the
    /// object it points back at is prefixed `<ref *N>`. Without this the walk
    /// only stopped when the depth limit turned the back-edge into `[Object]`,
    /// so `const c={a:1}; c.c=c` printed the misleading
    /// `{ a: 1, c: { a: 1, c: { a: 1, c: [Object] } } }` instead of
    /// `<ref *1> { a: 1, c: [Circular *1] }`.
    ///
    /// The `*N` id is only assigned when the back-edge is reached, i.e. while
    /// the target's own children are being rendered — so the prefix can only be
    /// decided after `inspect_value` returns.
    /// Whether `v` renders as a LEAF — a finished string produced without
    /// recursing into any child.
    ///
    /// Node assigns `ctx.currentDepth = recurseTimes` in `formatRaw`, but only
    /// after the early returns for the shapes that answer immediately: a bare
    /// Date is its ISO string, a regex is its literal, an empty container is its
    /// braces, and a Buffer is whatever its `[util.inspect.custom]` says. None of
    /// those record a depth, so a group containing one is not pushed over the
    /// `compact` threshold by it — `util.inspect([new Date(0), null], { compact:
    /// 1 })` stays on one line. Charging them a level broke exactly those groups.
    fn renders_without_expanding(&self, v: &Value) -> bool {
        let plain_props = |p: &IndexMap<String, Value>| p.keys().all(|k| k.starts_with("@@"));
        match self.get(v) {
            // A regex never recurses, with or without its hidden `lastIndex`.
            Some(JsObj::RegExp(_)) => true,
            Some(JsObj::Map { entries, .. }) => entries.is_empty(),
            Some(JsObj::Set { entries, .. }) => entries.is_empty(),
            Some(JsObj::Array(items)) => items.is_empty() && self.own_symbol_entries(v).is_empty(),
            Some(JsObj::Object(p)) => match p.get("@@native").map(|t| self.str_of(t)).as_deref() {
                Some("Buffer") => inspect_custom(),
                // Own properties added to a Date DO get expanded after it.
                Some("Date") => plain_props(p),
                Some(_) => false,
                None => plain_props(p) && self.own_symbol_entries(v).is_empty(),
            },
            _ => false,
        }
    }

    fn inspect_lvl(&self, v: &Value, indent: usize, st: &mut InspectCycles) -> String {
        if !matches!(v, Value::Obj(_)) {
            return self.inspect_value(v, indent, st);
        }
        match custom_render(v) {
            Some(CustomRender::Text(s)) => {
                return s.replace('\n', &format!("\n{}", " ".repeat(indent)))
            }
            Some(CustomRender::Value(r)) => return self.inspect_lvl(&r, indent, st),
            None => {}
        }
        if st.seen.iter().any(|p| self.strict_eq(p, v)) {
            return format!("[Circular *{}]", st.mark(self, v));
        }
        st.seen.push(v.clone());
        // Node ASSIGNS `ctx.currentDepth = recurseTimes` on entry to each value
        // it expands — not a running maximum — so after the children have been
        // rendered it holds the depth of the last chain below this group, which
        // is what `reduceToSingleString` compares. A value the depth limit
        // stubs out as `[Object]` is never expanded and must not count, or an
        // object whose deepest level was elided would break where node joins.
        // Only a value node actually EXPANDS advances the depth. A string,
        // symbol or bigint is a JS primitive that this host happens to store on
        // the heap, so it reaches here as `Value::Obj` where an unboxed number
        // returns above — and counting it as a level made any group holding one
        // look deeper than it was. Under `compact: 1` that is the difference
        // between node's `Map(2) { 'k2' => 8, 'j' => 5 }` and breaking the same
        // Map across four lines, because its string KEYS were being charged a
        // nesting level.
        if indent as i64 <= inspect_indent_limit()
            && !is_primitive(self, v)
            && !self.renders_without_expanding(v)
        {
            st.deepest = indent;
        }
        let body = self.inspect_value(v, indent, st);
        st.seen.pop();
        match st.id_of(self, v) {
            Some(id) => format!("<ref *{id}> {body}"),
            None => body,
        }
    }

    /// The rendering itself, once `inspect_lvl` has established that `v` is not
    /// a back-edge into an object already on the stack.
    fn inspect_value(&self, v: &Value, indent: usize, st: &mut InspectCycles) -> String {
        if let Some(s) = self.inspect_wrapper(v, indent, st) {
            return s;
        }
        match v {
            Value::Undef => "undefined".into(),
            Value::Bool(b) => if *b { "true" } else { "false" }.into(),
            Value::Int(n) => inspect_number(n.to_string()),
            // `util.inspect` distinguishes negative zero; `String(-0)` does not.
            Value::Float(f) if *f == 0.0 && f.is_sign_negative() => "-0".into(),
            Value::Float(f) => inspect_number(fmt_number(*f)),
            Value::Str(s) => inspect_string(s),
            Value::Obj(_) => match self.get(v) {
                Some(JsObj::Str(s)) => inspect_string(s),
                Some(JsObj::Null) => "null".into(),
                // `util.inspect` renders a bigint with the `n` suffix, a regex bare.
                Some(JsObj::BigInt(b)) => format!("{}n", inspect_number(b.to_string())),
                // `lastIndex` is a non-enumerable own property of every regex,
                // so `showHidden` (and therefore `%o`) appends it:
                // `/x/g { [lastIndex]: 0 }`.
                // Own enumerable properties a script added follow the literal:
                // `/x/g { y: 2 }`.
                Some(JsObj::RegExp(r)) => {
                    let prefix = self.literal_prefix(v, "RegExp");
                    let body = format!("{prefix}/{}/{}", r.source, r.flags);
                    let mut inner: Vec<String> = Vec::new();
                    if inspect_show_hidden() {
                        inner.push(format!("[lastIndex]: {}", r.last_index.get()));
                    }
                    inner.extend(self.own_prop_parts(v, indent, st));
                    if inner.is_empty() {
                        return body;
                    }
                    if indent as i64 > inspect_indent_limit() {
                        return "[RegExp]".into();
                    }
                    self.render_based(&inner, &body, indent, st)
                }
                // `util.inspect` on node v26.7.0 renders a proxy as
                // `Proxy(<target>)` — the target's own rendering, wrapped. It
                // deliberately does NOT run the handler's traps, so this stays a
                // pure `&self` read like every other inspect arm.
                // `showProxy` (and `%o`) shows both halves: `Proxy [ target, handler ]`.
                Some(JsObj::Proxy {
                    target, handler, ..
                }) if inspect_show_proxy() => {
                    if indent as i64 > inspect_indent_limit() {
                        return "Proxy [Array]".into();
                    }
                    let inner = vec![
                        self.inspect_lvl(target, indent + 2, st),
                        self.inspect_lvl(handler, indent + 2, st),
                    ];
                    self.render_array(
                        &inner,
                        &[target.clone(), handler.clone()],
                        indent,
                        ArrayLayout {
                            has_props: false,
                            has_tail: false,
                            base: "Proxy ",
                        },
                        st,
                    )
                }
                Some(JsObj::Proxy { target, .. }) => {
                    format!("Proxy({})", self.inspect_lvl(target, indent, st))
                }
                // `arguments` is backed by an Array but is an ordinary-shaped
                // exotic to util.inspect: node prints its indices as quoted
                // keys under the `[Arguments]` tag, `[Arguments] { '0': 1 }`.
                Some(JsObj::Array(items)) if crate::builtins::is_arguments_h(self, v) => {
                    if indent as i64 > inspect_indent_limit() {
                        return "[Arguments]".into();
                    }
                    let mut inner: Vec<String> = items
                        .iter()
                        .enumerate()
                        .map(|(i, x)| format!("'{i}': {}", self.inspect_lvl(x, indent + 2, st)))
                        .collect();
                    inner.extend(self.own_prop_parts(v, indent, st));
                    if inner.is_empty() {
                        return "[Arguments] {}".into();
                    }
                    self.render_object(&inner, "[Arguments] ", indent, st)
                }
                Some(JsObj::Array(items)) => {
                    // Own enumerable non-index string props (e.g. a `str.match(re)`
                    // result's `index`/`input`/`groups`, or a user-assigned
                    // `arr.foo`) render after the elements, as `key: value`.
                    let prop_keys: Vec<String> = self
                        .fn_prop_keys(v)
                        .into_iter()
                        .filter(|k| !k.starts_with("@@") && self.prop_attrs(v, k).enumerable)
                        .collect();
                    // An own enumerable SYMBOL-keyed property renders after the
                    // string keys as `Symbol(desc): value`, as it does on an
                    // object receiver.
                    // An instance of an Array SUBCLASS leads with its
                    // constructor and length, `Bar(2) [ 1, 2 ]`, as node's
                    // `getPrefix` does for any non-`Array` constructor.
                    let sub = match self.proto_of(v) {
                        Some(_) => self.ctor_name(v),
                        None => String::new(),
                    };
                    let base = if sub.is_empty() || sub == "Array" {
                        String::new()
                    } else {
                        format!("{sub}({}) ", items.len())
                    };
                    let sym_entries = self.own_symbol_entries(v);
                    // Under `showHidden` even an empty array has something to
                    // show — node prints `[ [length]: 0 ]`, not `[]`.
                    if items.is_empty()
                        && prop_keys.is_empty()
                        && sym_entries.is_empty()
                        && !inspect_show_hidden()
                    {
                        return format!("{base}[]");
                    }
                    // Node's default inspect depth is 2 (root = depth 0); deeper
                    // nesting collapses to `[Array]`. indent grows by 2 per level.
                    if indent as i64 > inspect_indent_limit() {
                        return "[Array]".into();
                    }
                    // `util.inspect`'s `maxArrayLength` (default 100): only the
                    // first 100 elements are formatted, and the rest collapse to
                    // a `... N more items` entry. Without the cap a 120-element
                    // array printed all 120 — and, because the grid column width
                    // is computed from what is SHOWN, every column was also one
                    // character wider than node's.
                    // A SPARSE array takes node's `formatSpecialArray` path: an
                    // elided run renders as `<N empty items>` rather than as the
                    // `undefined` it reads back as.
                    let (mut inner, has_tail) = if self.has_holes(v) {
                        self.inspect_sparse(v, items, indent, st)
                    } else {
                        let shown = items.len().min(inspect_max_array_length());
                        let mut inner: Vec<String> = items[..shown]
                            .iter()
                            .map(|x| self.inspect_lvl(x, indent + 2, st))
                            .collect();
                        let remaining = items.len() - shown;
                        if remaining > 0 {
                            let unit = if remaining == 1 { "item" } else { "items" };
                            inner.push(format!("... {remaining} more {unit}"));
                        }
                        (inner, remaining > 0)
                    };
                    // `showHidden` exposes the non-enumerable `length`, which an
                    // array always has. It sorts BEFORE any own property node
                    // shows (`[ 1, [length]: 1, x: 2 ]`) and, being an entry
                    // rather than an element, it also turns the column grid off —
                    // which is why a ten-element array under `showHidden` prints
                    // on one line rather than as a grid.
                    let show_hidden = inspect_show_hidden();
                    if show_hidden {
                        inner.push(format!("[length]: {}", items.len()));
                    }
                    let has_props = show_hidden || !prop_keys.is_empty() || !sym_entries.is_empty();
                    for k in &prop_keys {
                        let val = self.fn_prop(v, k).unwrap_or(Value::Undef);
                        inner.push(format!(
                            "{}: {}",
                            fmt_key(k),
                            self.inspect_lvl(&val, indent + 2, st)
                        ));
                    }
                    for (k, val) in &sym_entries {
                        let label = match self.symbol_of_key(k) {
                            Some(s) => self.inspect(&s),
                            None => continue,
                        };
                        inner.push(format!(
                            "{label}: {}",
                            self.inspect_lvl(val, indent + 2, st)
                        ));
                    }
                    self.render_array(
                        &inner,
                        items,
                        indent,
                        ArrayLayout {
                            has_props,
                            has_tail,
                            base: &base,
                        },
                        st,
                    )
                }
                // `URLSearchParams` renders its pairs, not its slots:
                // `URLSearchParams { 'a' => '1', 'b' => '2' }`. Keys repeat,
                // which is why it is a pair list rather than a Map rendering.
                Some(JsObj::Object(props))
                    if props.get("@@native").map(|t| self.str_of(t)).as_deref()
                        == Some("URLSearchParams") =>
                {
                    let pairs: Vec<Value> = match props.get("@@pairs").and_then(|a| self.get(a)) {
                        Some(JsObj::Array(items)) => items.clone(),
                        _ => Vec::new(),
                    };
                    if pairs.is_empty() {
                        return "URLSearchParams {}".into();
                    }
                    let inner: Vec<String> = pairs
                        .iter()
                        .filter_map(|kv| match self.get(kv) {
                            Some(JsObj::Array(p)) if p.len() == 2 => Some(format!(
                                "{} => {}",
                                self.inspect_lvl(&p[0], indent + 2, st),
                                self.inspect_lvl(&p[1], indent + 2, st)
                            )),
                            _ => None,
                        })
                        .collect();
                    self.render_object(&inner, "URLSearchParams ", indent, st)
                }
                // A typed array renders as `Uint8Array(3) [ 1, 2, 3 ]` — its
                // constructor and length, then the elements laid out exactly as
                // an array's. Without this it fell through to the generic object
                // arm and printed the `{ length, byteLength, byteOffset,
                // BYTES_PER_ELEMENT }` bookkeeping instead of the CONTENTS,
                // which is the whole reason anyone logs one.
                Some(JsObj::Object(props))
                    if props.get("@@native").map(|t| self.str_of(t)).as_deref()
                        == Some("TypedArray") =>
                {
                    let kind = props
                        .get("@@kind")
                        .map(|k| self.str_of(k))
                        .unwrap_or_else(|| "TypedArray".into());
                    // Rendered as STRINGS: a 64-bit view's elements are BigInts,
                    // which this shared borrow cannot allocate as values.
                    let elems = crate::stdlib::typedarray::elems_display(self, v);
                    // The grid layout sizes its columns from the VALUES; a
                    // 64-bit view's come back as `undefined` (no allocation is
                    // possible here), which only affects column padding.
                    let vals = crate::stdlib::typedarray::elems_with_host(self, v);
                    let base = self.builtin_prefix(v, &kind, Some(elems.len()));
                    if indent as i64 > inspect_indent_limit() {
                        return self.builtin_depth_stub(v, &kind);
                    }
                    let shown = elems.len().min(inspect_max_array_length());
                    let mut inner: Vec<String> = elems[..shown].to_vec();
                    let remaining = elems.len() - shown;
                    if remaining > 0 {
                        let unit = if remaining == 1 { "item" } else { "items" };
                        inner.push(format!("... {remaining} more {unit}"));
                    }
                    // A view's whole identity — its element width, its window
                    // onto the backing store, and the store itself — is
                    // non-enumerable, so `showHidden` is the only way to see it.
                    // `util.format('%o', view)` goes through here, since `%o`
                    // implies `showHidden`.
                    let show_hidden = inspect_show_hidden();
                    if show_hidden {
                        let bpe = crate::stdlib::typedarray::bytes_per_element(&kind);
                        let byte_offset = props
                            .get("byteOffset")
                            .map(|x| self.to_number(x))
                            .unwrap_or(0.0);
                        inner.push(format!("[BYTES_PER_ELEMENT]: {bpe}"));
                        inner.push(format!("[length]: {}", elems.len()));
                        inner.push(format!("[byteLength]: {}", elems.len() * bpe));
                        inner.push(format!("[byteOffset]: {}", fmt_number(byte_offset)));
                        // An ArrayBuffer reached AS a view's backing store is
                        // rendered by node WITHOUT its contents — just
                        // `ArrayBuffer { [byteLength]: N }` — even though the
                        // same buffer inspected on its own leads with
                        // `[Uint8Contents]`. Recursing through the normal
                        // ArrayBuffer branch therefore printed the bytes twice,
                        // once as the view's elements and again as the store's.
                        let buf_len = props
                            .get("@@buffer")
                            .and_then(|b| self.get(b))
                            .and_then(|o| match o {
                                JsObj::Object(bp) => bp.get("@@bytes").cloned(),
                                _ => None,
                            })
                            .and_then(|b| {
                                self.get(&b).map(|o| match o {
                                    JsObj::Array(items) => items.len(),
                                    _ => 0,
                                })
                            })
                            .unwrap_or(0);
                        inner.push(format!(
                            "[buffer]: ArrayBuffer {{ [byteLength]: {buf_len} }}"
                        ));
                    }
                    let own = self.own_prop_parts(v, indent, st);
                    let has_props = show_hidden || !own.is_empty();
                    inner.extend(own);
                    self.render_array(
                        &inner,
                        &vals,
                        indent,
                        ArrayLayout {
                            has_props,
                            has_tail: remaining > 0,
                            base: &base,
                        },
                        st,
                    )
                }
                // An `ArrayBuffer` renders its CONTENTS, which is the only way
                // to see them — it exposes no indices of its own:
                // `ArrayBuffer { [Uint8Contents]: <00 01>, [byteLength]: 2 }`.
                Some(JsObj::Object(props))
                    if props.get("@@native").map(|t| self.str_of(t)).as_deref()
                        == Some("ArrayBuffer") =>
                {
                    if indent as i64 > inspect_indent_limit() {
                        return self.builtin_depth_stub(v, "ArrayBuffer");
                    }
                    let bytes = crate::stdlib::buffer::window_bytes_h(self, props);
                    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
                    let mut parts = vec![
                        format!("[Uint8Contents]: <{}>", hex.join(" ")),
                        format!("[byteLength]: {}", bytes.len()),
                    ];
                    if props.contains_key("@@maxByteLength") {
                        let max = props
                            .get("@@maxByteLength")
                            .map(|m| self.to_number(m))
                            .unwrap_or(0.0);
                        parts.insert(1, format!("maxByteLength: {}", fmt_number(max)));
                    }
                    parts.extend(self.own_prop_parts(v, indent, st));
                    self.render_object(
                        &parts,
                        &self.builtin_prefix(v, "ArrayBuffer", None),
                        indent,
                        st,
                    )
                }
                // A live Map/Set iterator shows what it has left to yield, as
                // node's `formatIterator` does: `[Map Entries] { [ 1, 'a' ] }`,
                // `[Set Iterator] { 1 }`, and `{  }` once it is exhausted.
                Some(JsObj::Object(_))
                    if crate::builtins::collection_iterator_view(self, v).is_some() =>
                {
                    let (brand, rest) = crate::builtins::collection_iterator_view(self, v)
                        .unwrap_or(("Map Iterator", Vec::new()));
                    if indent as i64 > inspect_indent_limit() {
                        let stub = if brand.starts_with("Map") {
                            "Map Iterator"
                        } else {
                            "Set Iterator"
                        };
                        return format!("[Object [{stub}]]");
                    }
                    let entries = brand.ends_with("Entries");
                    let shown = rest.len().min(100);
                    let mut inner: Vec<String> = rest[..shown]
                        .iter()
                        .map(|(k, val)| {
                            let ks = self.inspect_lvl(k, indent + 2, st);
                            if entries {
                                let vs = self.inspect_lvl(val, indent + 2, st);
                                format!("[ {ks}, {vs} ]")
                            } else {
                                ks
                            }
                        })
                        .collect();
                    if rest.len() > shown {
                        let more = rest.len() - shown;
                        inner.push(format!(
                            "... {more} more item{}",
                            if more == 1 { "" } else { "s" }
                        ));
                    }
                    if inner.is_empty() {
                        return format!("[{brand}] {{  }}");
                    }
                    self.render_object(&inner, &format!("[{brand}] "), indent, st)
                }
                // A `Date` renders as its ISO-8601 form. Its time value lives in
                // the internal `@@ms` slot, which the generic object branch below
                // does not show, so without this arm every Date printed as `{}` —
                // including through `console.log(d)`, inside arrays, objects and
                // Maps, and in an `assert` diff.
                Some(JsObj::Object(props))
                    if props.get("@@native").map(|t| self.str_of(t)).as_deref() == Some("Date") =>
                {
                    let base = format!(
                        "{}{}",
                        self.literal_prefix(v, "Date"),
                        crate::stdlib::date::inspect_with_host(self, v)
                    );
                    // Own properties added to a Date follow the date itself, the
                    // way node appends them: `2020-01-01T00:00:00.000Z { x: 1 }`.
                    let inner = self.own_prop_parts(v, indent, st);
                    self.render_based(&inner, &base, indent, st)
                }
                // A `Buffer` renders as `<Buffer 01 02 03>` — hex bytes, capped
                // at 50 with a `... N more byte(s)` tail, exactly as
                // `util.inspect` does. Without this a `console.log(buf)` (the
                // single most common thing anyone does with a Buffer) printed
                // the internal `{ length, byteLength, … }` bookkeeping.
                Some(JsObj::Object(props))
                    if props.get("@@native").map(|t| self.str_of(t)).as_deref()
                        == Some("Buffer") =>
                {
                    let bytes = crate::stdlib::buffer::window_bytes_h(self, props);
                    // `<Buffer …>` is Buffer's `[util.inspect.custom]` hook, not
                    // the shape of the object. Under `customInspect: false` node
                    // does not call that hook and falls back to the generic
                    // byte-view rendering — which is what an `assert` diff shows,
                    // since assert inspects with the hook disabled so that a
                    // failure names the differing BYTE rather than two opaque hex
                    // blobs. The constructor is `Buffer` while the brand is still
                    // `Uint8Array`, so node prints both.
                    if !inspect_custom() {
                        let base = format!("Buffer({}) [Uint8Array] ", bytes.len());
                        if indent as i64 > inspect_indent_limit() {
                            return "[Buffer [Uint8Array]]".into();
                        }
                        let shown = bytes.len().min(inspect_max_array_length());
                        let mut inner: Vec<String> =
                            bytes[..shown].iter().map(|b| b.to_string()).collect();
                        let vals: Vec<Value> = bytes[..shown]
                            .iter()
                            .map(|b| Value::Float(*b as f64))
                            .collect();
                        let remaining = bytes.len() - shown;
                        if remaining > 0 {
                            let unit = if remaining == 1 { "item" } else { "items" };
                            inner.push(format!("... {remaining} more {unit}"));
                        }
                        return self.render_array(
                            &inner,
                            &vals,
                            indent,
                            ArrayLayout {
                                has_props: false,
                                has_tail: remaining > 0,
                                base: &base,
                            },
                            st,
                        );
                    }
                    const MAX: usize = 50;
                    let shown: Vec<String> =
                        bytes.iter().take(MAX).map(|b| format!("{b:02x}")).collect();
                    let mut out = format!("<Buffer {}", shown.join(" "));
                    if bytes.len() > MAX {
                        let more = bytes.len() - MAX;
                        let unit = if more == 1 { "byte" } else { "bytes" };
                        out.push_str(&format!(" ... {more} more {unit}"));
                    }
                    // node appends what `inspect(extras, { breakLength: Infinity,
                    // compact: true })` prints between its braces.
                    for part in self.own_prop_parts(v, indent, st) {
                        out.push_str(&format!(", {part}"));
                    }
                    out.push('>');
                    out
                }
                // An Error inspects as its `.stack` — never as an object literal
                // exposing the internal `message`/`stack` slots. Any own property
                // a script added beyond those follows in braces, as V8 renders
                // it: `Error: x\n    at … { code: 'C' }`.
                Some(JsObj::Object(_)) if self.error_to_string(v).is_some() => {
                    let mut stack = lookup_chain(self, v, "stack")
                        .map(|s| self.str_of(&s))
                        // node's `getStackString` falls back on a FALSY stack, so
                        // `err.stack = ""` still prints `[Error: m]`.
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| self.error_to_string(v).unwrap_or_default());
                    // A `DOMException` prints its CLASS and then its name —
                    // `DOMException [AbortError]: m` — where a plain error
                    // prints only its stack head.
                    if let Some(JsObj::Object(p)) = self.get(v) {
                        if let Some(n) = p.get("@@domName") {
                            let name = self.str_of(n);
                            stack = format!(
                                "DOMException [{name}]{}",
                                stack.strip_prefix(&name).unwrap_or(&stack)
                            );
                        }
                    }
                    self.format_error_tail(v, stack, indent, st)
                }
                Some(JsObj::Object(props)) => {
                    // Instances print with their constructor name as a prefix
                    // (`C { x: 1 }`); plain objects have none; a null-prototype
                    // object (e.g. an `Object.groupBy` result) is tagged
                    // `[Object: null prototype]`.
                    let ctor = match self.ctor_name(v) {
                        n if n.is_empty() => "Object".to_string(),
                        n => n,
                    };
                    // A native class that node gives a CUSTOM inspect to prints
                    // the accessor values it curates rather than the instance's
                    // own properties, which are hidden slots and print as
                    // nothing. `TextEncoder`'s omits the class name entirely.
                    let native = props.get("@@native").map(|t| self.str_of(t));
                    let (inspect_members, show_class) = native
                        .as_deref()
                        .map(crate::stdlib::instance_inspect_members)
                        .unwrap_or((&[], true));
                    // A class with a custom inspect prints ONLY what that
                    // inspect curates: a subclass's own properties and the
                    // inherited `Symbol.toStringTag` suffix are both left out,
                    // so `class S extends AbortController { z = 1 }` prints as
                    // `S { signal: … }`, not `S [AbortController] { z: 1, … }`.
                    let curated = native
                        .as_deref()
                        .map(crate::stdlib::instance_inspect_is_custom)
                        .unwrap_or(false);
                    let plain_prefix = if ctor == "Object" || !show_class {
                        String::new()
                    } else {
                        format!("{ctor} ")
                    };
                    let prefix = if props.contains_key(ESM_NAMESPACE_SNAPSHOT) {
                        "[Module: null prototype] ".to_string()
                    } else if self.inspects_null_proto(v) {
                        "[Object: null prototype] ".to_string()
                    } else {
                        // An inherited `Symbol.toStringTag` shows as `Ctor [Tag] `,
                        // native classes included: a `SecretKeyObject` prints as
                        // `SecretKeyObject [KeyObject] {}`.
                        match self.inspect_tag(v) {
                            Some(t) if t != ctor && !curated => format!("{ctor} [{t}] "),
                            _ => plain_prefix.clone(),
                        }
                    };
                    // Skip node-js's internal slots (`@@native`, `@@bytes`, …) and
                    // nothing else: a real symbol-keyed own property is a
                    // visible one and renders as `Symbol(desc): value`.
                    // An own ACCESSOR has no value to print: node shows the
                    // label `[Getter]` / `[Setter]` / `[Getter/Setter]` in its
                    // place. It is found through the `@@ord:` marker the
                    // property map holds for it, which is also what puts it in
                    // declaration order among the data properties. Without this
                    // an accessor rendered as nothing at all — `{ get z(){} }`
                    // printed `{}`.
                    // A DataView leads with its three view fields, bracketed as
                    // node's `formatRaw` prints them (`keys.unshift('byteLength',
                    // 'byteOffset', 'buffer')`), ahead of any own property.
                    let is_view = native.as_deref() == Some("DataView");
                    let view_fields: &[&str] = if is_view {
                        &["byteLength", "byteOffset", "buffer"]
                    } else {
                        &[]
                    };
                    if is_view && indent as i64 > inspect_indent_limit() {
                        return self.builtin_depth_stub(v, "DataView");
                    }
                    let prefix = if is_view {
                        self.builtin_prefix(v, "DataView", None)
                    } else {
                        prefix
                    };
                    let mut shown: Vec<(String, Result<&Value, AccessorShown>)> = view_fields
                        .iter()
                        .filter_map(|k| props.get(*k).map(|val| (format!("[{k}]"), Ok(val))))
                        .collect();
                    shown.extend(props.iter().filter(|_| !curated).filter_map(|(k, val)| {
                        match k.strip_prefix(ORD_MARKER) {
                            // A SYMBOL-keyed accessor is listed with the other
                            // symbol keys below, after every string key.
                            Some(real) if is_symbol_key(real) => None,
                            Some(real) => {
                                let attrs = self.prop_attrs(v, real);
                                let label = self.accessor_label(v, real)?;
                                // Under `getters`, the value the pre-pass read.
                                let read = getter_render(v, real);
                                attrs
                                    .enumerable
                                    .then(|| (fmt_key(real), Err((label, read))))
                            }
                            // Only an ENUMERABLE own property is shown, as node
                            // does: a native instance keeps bookkeeping (a
                            // `URLSearchParams`'s `size`) as a hidden own slot,
                            // and printing it would report a spec getter as data.
                            None if !k.starts_with("@@") && self.prop_attrs(v, k).enumerable => {
                                Some((fmt_key(k), Ok(val)))
                            }
                            None => None,
                        }
                    }));
                    // The curated accessor values, read from the hidden slots the
                    // getters read, in the order node prints them.
                    for name in inspect_members {
                        if let Some(val) = props.get(&format!("@@{name}")) {
                            shown.push(((*name).to_string(), Ok(val)));
                        }
                    }
                    // Symbol keys, data and accessor alike, in insertion order.
                    // An accessor's ordering marker resolves back to its symbol;
                    // without this arm `{ get [Symbol.iterator]() {} }` printed
                    // its getter under the internal `'@@iterator'` spelling.
                    shown.extend(props.iter().filter_map(|(k, val)| {
                        if let Some(real) = k.strip_prefix(ORD_MARKER) {
                            let sym = self.symbol_of_key(real)?;
                            if !self.prop_attrs(v, real).enumerable {
                                return None;
                            }
                            let label = self.accessor_label(v, real)?;
                            return Some((
                                self.inspect(&sym),
                                Err((label, getter_render(v, real))),
                            ));
                        }
                        let sym = self.symbol_of_key(k)?;
                        self.prop_attrs(v, k)
                            .enumerable
                            .then(|| (self.inspect(&sym), Ok(val)))
                    }));
                    if shown.is_empty() {
                        return format!("{prefix}{{}}");
                    }
                    // Depth limit (Node default 2): deeper objects collapse to
                    // `[Object]` (or `[ClassName]` for a named instance).
                    if indent as i64 > inspect_indent_limit() {
                        return if self.inspects_null_proto(v) {
                            // Already bracketed (`[Object: null prototype]`).
                            prefix.trim_end().to_string()
                        } else if plain_prefix.is_empty() {
                            "[Object]".into()
                        } else {
                            format!("[{}]", plain_prefix.trim_end())
                        };
                    }
                    let inner: Vec<String> = shown
                        .iter()
                        .map(|(k, val)| match val {
                            Ok(val) => format!("{k}: {}", self.inspect_lvl(val, indent + 2, st)),
                            Err((label, None)) => format!("{k}: [{label}]"),
                            // node's `formatProperty` under `getters`: an object
                            // follows the bracket, anything else goes inside it.
                            Err((label, Some(Ok(got)))) => {
                                if matches!(got, Value::Obj(_))
                                    && !is_primitive(self, got)
                                    && !self.is_null(got)
                                {
                                    format!(
                                        "{k}: [{label}] {}",
                                        self.inspect_lvl(got, indent + 2, st)
                                    )
                                } else {
                                    format!(
                                        "{k}: [{label}: {}]",
                                        self.inspect_lvl(got, indent + 2, st)
                                    )
                                }
                            }
                            Err((label, Some(Err(e)))) => {
                                format!("{k}: [{label}: <Inspection threw ({})>]", self.str_of(e))
                            }
                        })
                        .collect();
                    self.render_object(&inner, &prefix, indent, st)
                }
                Some(JsObj::Symbol { desc, .. }) => match desc {
                    Some(d) => format!("Symbol({d})"),
                    None => "Symbol()".into(),
                },
                Some(JsObj::Class(c)) => {
                    // Named like a function (`callable_name`), so a class
                    // expression picks up its inferred binding name, and one
                    // with no name at all prints `(anonymous)`. node's
                    // `getClassBase` appends `extends <name>` only when the
                    // parent HAS a name: `class extends null {}` prints
                    // without it.
                    let mut name = self.callable_name(v);
                    if name.is_empty() {
                        name = "(anonymous)".into();
                    }
                    let pname = c
                        .parent
                        .as_ref()
                        .map(|p| self.callable_name(p))
                        .unwrap_or_default();
                    let base = if pname.is_empty() {
                        format!("[class {name}]")
                    } else {
                        format!("[class {name} extends {pname}]")
                    };
                    self.with_callable_props(v, base, indent, st)
                }
                // A Map/Set renders its members at the NEXT nesting level, and
                // collapses to `[Map]`/`[Set]` past the depth limit exactly as an
                // array collapses to `[Array]`. Both used to recurse through
                // `inspect`, which restarts at indent 0, so the depth gate never
                // fired: nesting printed one level too deep at every depth
                // (measured on node v26.7.0, four nested Maps print
                // `Map(1) { 'a' => Map(1) { 'b' => Map(1) { 'c' => [Map] } } }`),
                // and a SELF-referential Map or Set recursed forever and aborted
                // the process — `const m=new Map(); m.set('m',m); console.log(m)`
                // died with `fatal runtime error: stack overflow`, which no
                // `try`/`catch` can see. An empty one still prints in full at any
                // depth, as `[]`/`{}` do.
                // A WEAK collection never shows its contents: node prints
                // `WeakMap { <items unknown> }` whether it holds anything or
                // not, because the entries are not enumerable by design.
                Some(JsObj::Map { weak: true, .. }) => {
                    self.render_slot(v, "WeakMap", "<items unknown>", indent, st)
                }
                Some(JsObj::Set { weak: true, .. }) => {
                    self.render_slot(v, "WeakSet", "<items unknown>", indent, st)
                }
                Some(JsObj::Map { entries, .. }) => {
                    let extra = self.own_prop_parts(v, indent, st);
                    let prefix = self.builtin_prefix(v, "Map", Some(entries.len()));
                    if entries.is_empty() && extra.is_empty() {
                        return format!("{prefix}{{}}");
                    }
                    if indent as i64 > inspect_indent_limit() {
                        return self.builtin_depth_stub(v, "Map");
                    }
                    let mut inner: Vec<String> = entries
                        .values()
                        .map(|(k, val)| {
                            // Sequenced, not nested in one `format!`: both arms
                            // need the same `&mut` cycle state.
                            let ks = self.inspect_lvl(k, indent + 2, st);
                            let vs = self.inspect_lvl(val, indent + 2, st);
                            format!("{ks} => {vs}")
                        })
                        .collect();
                    inner.extend(extra);
                    // Laid out by the SAME routine as a plain object, not joined
                    // onto one line unconditionally. `Map`/`Set` were the only
                    // containers that never consulted `breakLength` or `compact`,
                    // so every collection wide enough to wrap printed as one long
                    // line: node breaks a seven-member Set of ten-character
                    // strings across seven lines, and `util.inspect(m, {compact:
                    // false})` — which assert's own diff renderer depends on —
                    // could not break a Map at all. Node builds these through
                    // `reduceToSingleString` with `braces[0]` of `Map(n) {`, which
                    // is this `prefix` (the trailing space is the brace gap).
                    self.render_object(&inner, &prefix, indent, st)
                }
                Some(JsObj::Set { entries, .. }) => {
                    let extra = self.own_prop_parts(v, indent, st);
                    let prefix = self.builtin_prefix(v, "Set", Some(entries.len()));
                    if entries.is_empty() && extra.is_empty() {
                        return format!("{prefix}{{}}");
                    }
                    if indent as i64 > inspect_indent_limit() {
                        return self.builtin_depth_stub(v, "Set");
                    }
                    let mut inner: Vec<String> = entries
                        .values()
                        .map(|v| self.inspect_lvl(v, indent + 2, st))
                        .collect();
                    inner.extend(extra);
                    // Same layout routine as a Map (see above). Note node does
                    // NOT column-group a wide Set the way it grids an array:
                    // `groupArrayElements` is reached only from the list
                    // formatter, so a 30-member Set is thirty lines.
                    self.render_object(&inner, &prefix, indent, st)
                }
                // The brand is `Symbol.toStringTag`, which an async generator
                // inherits as `AsyncGenerator`.
                Some(JsObj::Generator { .. }) if self.is_async_gen_val(v) => {
                    "Object [AsyncGenerator] {}".into()
                }
                Some(JsObj::Generator { .. }) => "Object [Generator] {}".into(),
                Some(JsObj::Iter { array: Some(_), .. }) => "Object [Array Iterator] {}".into(),
                // node lists what a URLSearchParams iterator has left; every other
                // built-in iterator prints as an empty object under its brand.
                Some(JsObj::Iter {
                    items,
                    idx,
                    brand: Some(b),
                    ..
                }) => {
                    if *b == "URLSearchParams Iterator" {
                        let rest: Vec<String> = items[(*idx).min(items.len())..]
                            .iter()
                            .map(|v| self.inspect_lvl(v, indent + 2, st))
                            .collect();
                        format!("{b} {{ {} }}", rest.join(", "))
                    } else {
                        format!("Object [{b}] {{}}")
                    }
                }
                Some(JsObj::Promise { id }) => match self.promises.get(*id as usize) {
                    Some(c) => {
                        let slot = match c.state {
                            PromiseState::Pending => "<pending>".to_string(),
                            PromiseState::Fulfilled => self.inspect_lvl(&c.value, indent + 2, st),
                            PromiseState::Rejected => {
                                format!("<rejected> {}", self.inspect_lvl(&c.value, indent + 2, st))
                            }
                        };
                        self.render_slot(v, "Promise", &slot, indent, st)
                    }
                    None => "Promise { <pending> }".into(),
                },
                Some(JsObj::Func(f)) => {
                    // `callable_name`, not the FuncDef name: an anonymous
                    // function expression gets its name by inference from the
                    // binding it initialises (`const f = function(){}`), and
                    // that lands as an own `name` property.
                    let name = self.callable_name(v);
                    // util.inspect labels a function by its kind, the same
                    // string V8 gives it as `Symbol.toStringTag`:
                    // `[AsyncFunction: af]`, `[GeneratorFunction: g]`.
                    let kind = match self.funcs.get(f.def_id) {
                        Some(d) if d.is_generator && d.is_async => "AsyncGeneratorFunction",
                        Some(d) if d.is_generator => "GeneratorFunction",
                        Some(d) if d.is_async => "AsyncFunction",
                        _ => "Function",
                    };
                    let base = if name.is_empty() {
                        format!("[{kind} (anonymous)]")
                    } else {
                        format!("[{kind}: {name}]")
                    };
                    self.with_callable_props(v, base, indent, st)
                }
                Some(JsObj::Builtin(n)) => {
                    // A namespace object is not a function and must not be
                    // printed as one. The three ECMAScript namespaces carry a
                    // `Symbol.toStringTag` and inspect as `Object [Math] {}`;
                    // their members are all non-enumerable, so the braces really
                    // are empty. A `require()`d module namespace has no tag and
                    // node prints its members, which cannot be rendered here —
                    // formatting a member means allocating its value, and this
                    // runs under the host borrow.
                    if !builtin_is_callable(n) {
                        match crate::builtins::well_known_tag(self, v) {
                            Some(tag) => format!("Object [{tag}] {{}}"),
                            // `Set.prototype` inspects under the CONSTRUCTOR's
                            // name, not the key: node prints `Object [Set] {}`.
                            None => {
                                format!("Object [{}] {{}}", n.trim_end_matches(".prototype"))
                            }
                        }
                    } else {
                        // A measured core function can be anonymous (`os.freemem`
                        // is an arrow assigned by name-less property).
                        let base = match crate::builtins::builtin_name(n) {
                            "" => "[Function (anonymous)]".to_string(),
                            name => format!("[Function: {name}]"),
                        };
                        self.with_core_symbol_props(n, base, indent, st)
                    }
                }
                // A bound method is not anonymous: it is the prototype method it
                // resolves to, so `console.log(new Uint8Array(1).set)` reports
                // `[Function: set]`.
                Some(JsObj::BoundMethod { name, .. }) => format!("[Function: {name}]"),
                Some(JsObj::BoundFunc { target, .. }) => {
                    let n = self.callable_name(target);
                    self.with_callable_props(v, format!("[Function: bound {n}]"), indent, st)
                }
                _ => "undefined".into(),
            },
            _ => "undefined".into(),
        }
    }

    /// Append a core function's ENUMERABLE measured symbol-keyed properties
    /// (`CORE_SYMBOL_PROPS`) to its `[Function: f]` base, as `util.inspect`
    /// shows them: `setTimeout`'s `util.promisify.custom` getter as
    /// `[Getter]`, `os.freemem`'s `Symbol.toPrimitive` as the anonymous
    /// function it is. Rendered from the table alone: this runs under the host
    /// borrow, which neither a symbol nor a value can be allocated through.
    fn with_core_symbol_props(
        &self,
        ns: &str,
        base: String,
        indent: usize,
        st: &mut InspectCycles,
    ) -> String {
        let inner: Vec<String> = crate::builtins::core_symbol_props(ns)
            .iter()
            .filter(|row| row.3)
            .filter_map(|&(_, spelling, accessor, ..)| {
                let key = match spelling.strip_prefix("for:") {
                    Some(k) => format!("Symbol({k})"),
                    None => format!("Symbol(Symbol.{})", spelling.trim_start_matches("@@")),
                };
                let value = if accessor {
                    "[Getter]".to_string()
                } else {
                    let fn_key = crate::builtins::os_to_primitive_key(ns, spelling)?;
                    match crate::builtins::builtin_name(&fn_key) {
                        "" => "[Function (anonymous)]".to_string(),
                        name => format!("[Function: {name}]"),
                    }
                };
                Some(format!("{key}: {value}"))
            })
            .collect();
        if inner.is_empty() {
            return base;
        }
        self.render_based(&inner, &base, indent, st)
    }

    /// A builtin whose contents are one internal slot: `Promise { 1 }`,
    /// `WeakMap { <items unknown> }`, with own properties after it.
    fn render_slot(
        &self,
        v: &Value,
        tag: &str,
        slot: &str,
        indent: usize,
        st: &mut InspectCycles,
    ) -> String {
        let mut inner = vec![slot.to_string()];
        inner.extend(self.own_prop_parts(v, indent, st));
        self.render_object(&inner, &self.builtin_prefix(v, tag, None), indent, st)
    }

    /// Append a callable's own enumerable properties to its `[Function: f]` /
    /// `[class C]` base, the way `util.inspect` does: `[Function: f] { a: 1 }`.
    /// A callable with none renders as the bare base.
    fn with_callable_props(
        &self,
        v: &Value,
        base: String,
        indent: usize,
        st: &mut InspectCycles,
    ) -> String {
        let inner = self.own_prop_parts(v, indent, st);
        if inner.is_empty() {
            return base;
        }
        self.render_based(&inner, &base, indent, st)
    }

    /// Render a non-empty array's already-formatted element strings, applying
    /// Node's `util.inspect` layout: a single line when it fits, else a multi-line
    /// grid via `groupArrayElements` (for >6 entries), else one element per line.
    /// `values` is the raw element list (drives numeric right-alignment); `indent`
    /// is the array's own indentation level.
    fn render_array(
        &self,
        output: &[String],
        values: &[Value],
        indent: usize,
        opts: ArrayLayout<'_>,
        st: &InspectCycles,
    ) -> String {
        let ArrayLayout {
            has_props,
            has_tail,
            base,
        } = opts;
        // Group array elements together if the array has more than six entries.
        // Arrays carrying extra own props (`index`/`input`/… on a match result)
        // are never grid-grouped — Node lays those out plainly.
        // `compact: false` (held as 0) also turns the GRID off, not just the
        // single-line join. Node reaches `groupArrayElements` only under
        // `ctx.compact >= 1`, so `util.inspect(arr, { compact: false })` is one
        // element per line however many there are; without this gate a 30-element
        // array still came back column-aligned in three rows, which is the form
        // assert's diff renderer splits on — every array diff would have been
        // computed over grid rows instead of elements.
        let entries = output.len();
        let (lines, grouped) = if entries > 6 && !has_props && inspect_compact() >= 1 {
            group_array_elements(self, output, values, indent, has_tail)
        } else {
            (output.to_vec(), false)
        };
        // A typed array prints its constructor and length ahead of the brackets
        // (`Uint8Array(3) [ 1, 2, 3 ]`); node counts that as `base` in the
        // break-length seed, so a long tag wraps the list one entry sooner.
        if output.is_empty() {
            return format!("{base}[]");
        }
        // If no grouping happened, try to line everything up on a single line.
        if !grouped {
            // start = output.length + indentationLvl + braces[0].len(1) + base + 10
            let start = output.len() + indent + 1 + base.chars().count() + 10;
            if self.may_compact(indent, st) && is_below_break_length(output, start) {
                return format!("{base}[ {} ]", output.join(", "));
            }
        }
        // Otherwise: one (grouped or single) entry per line, indented by indent+2.
        let pad = " ".repeat(indent);
        let sep = format!(",\n{pad}  ");
        format!("{base}[\n{pad}  {}\n{pad}]", lines.join(&sep))
    }

    /// Render a non-empty object's already-formatted `key: value` strings with
    /// Node's `util.inspect` layout: a single line when it fits `breakLength`,
    /// else one property per line indented by `indent + 2`. `prefix` is the
    /// constructor/`[Object: null prototype]` tag (with trailing space) or empty.
    /// Mirrors `render_array`'s break decision, including the `compact` depth
    /// gate.
    /// Whether a group at `indent` may be joined onto one line.
    ///
    /// Node's `reduceToSingleString`: only while the subtree below this group is
    /// SHALLOWER than `compact` (default 3). `compact: false` is held as 0, so
    /// nothing qualifies and every group breaks.
    fn may_compact(&self, indent: usize, st: &InspectCycles) -> bool {
        let compact = inspect_compact();
        if compact < 1 {
            return false;
        }
        // Levels, not columns: the indent advances by two per level.
        let depth_below = (st.deepest.saturating_sub(indent)) / 2;
        (depth_below as i64) < compact
    }

    /// The rest of node's `formatError` once the stack head is settled: which
    /// own keys print, the `[...]` brackets for a stack without frames, the
    /// re-indentation of a nested stack, and `reduceToSingleString` with the
    /// stack as `base` (a multi-line stack forces the multi-line brace form).
    fn format_error_tail(
        &self,
        v: &Value,
        mut stack: String,
        indent: usize,
        st: &mut InspectCycles,
    ) -> String {
        let own = |k: &str| match self.get(v) {
            Some(JsObj::Object(p)) => p.get(k).cloned(),
            _ => None,
        };
        let string_in_stack = |k: &str, stack: &str| match lookup_chain(self, v, k) {
            Some(s) if self.type_of(&s) == "string" => stack.contains(&self.str_of(&s)),
            _ => true,
        };
        // Enumerable own keys, minus `stack` and a `message`/`name` the stack
        // already shows; then `cause` and an array `errors`, which print as
        // hidden keys even though they are non-enumerable.
        let mut keys: Vec<(String, bool)> = self
            .own_enum_key_names(v)
            .into_iter()
            .filter(|k| match k.as_str() {
                "stack" => false,
                "message" | "name" => !string_in_stack(k, &stack),
                _ => true,
            })
            .map(|k| (k, false))
            .collect();
        if own("cause").is_some() && !keys.iter().any(|(k, _)| k == "cause") {
            keys.push(("cause".into(), true));
        }
        if own("errors").is_some_and(|e| matches!(self.get(&e), Some(JsObj::Array(_))))
            && !keys.iter().any(|(k, _)| k == "errors")
        {
            keys.push(("errors".into(), true));
        }
        // Wrap the stack in brackets when no frame follows the message.
        let message = match lookup_chain(self, v, "message") {
            Some(m) if self.type_of(&m) == "string" => self.str_of(&m),
            _ => String::new(),
        };
        let pos = match stack.find(message.as_str()) {
            Some(i) if !message.is_empty() && i > 0 => i + message.len(),
            _ => 0,
        };
        if !stack[pos..].contains("\n    at") {
            stack = format!("[{stack}]");
        }
        if indent != 0 {
            stack = stack.replace('\n', &format!("\n{}", " ".repeat(indent)));
        }
        if keys.is_empty() {
            return stack;
        }
        let output: Vec<String> = keys
            .iter()
            .map(|(k, hidden)| {
                let val = self
                    .fn_prop(v, k)
                    .or_else(|| own(k))
                    .unwrap_or(Value::Undef);
                let key = if *hidden {
                    format!("[{k}]")
                } else {
                    fmt_key(k)
                };
                format!("{key}: {}", self.inspect_lvl(&val, indent + 2, st))
            })
            .collect();
        let start = output.len() + indent + 1 + stack.chars().count() + 10;
        if self.may_compact(indent, st)
            && !stack.contains('\n')
            && is_below_break_length(&output, start)
        {
            return format!("{stack} {{ {} }}", output.join(", "));
        }
        let pad = " ".repeat(indent);
        let sep = format!(",\n{pad}  ");
        format!("{stack} {{\n{pad}  {}\n{pad}}}", output.join(&sep))
    }

    fn render_object(
        &self,
        output: &[String],
        prefix: &str,
        indent: usize,
        st: &InspectCycles,
    ) -> String {
        // start = output.length + indentationLvl + braces[0].len + base(0) + 10.
        // For a tagged object Node folds the tag into `braces[0]` (e.g.
        // `"Point {"`, `"[Object: null prototype] {"`), so its length is the
        // prefix (which carries the trailing space) plus the `{`.
        self.render_braced(output, prefix, prefix.chars().count(), indent, st)
    }

    /// [`Self::render_object`] for a value whose own rendering leads the braces
    /// (`[Function: f] { a: 1 }`, a boxed primitive, a Date, a RegExp). Node
    /// keeps that text in `base`, whose joining space the width does not count.
    fn render_based(
        &self,
        output: &[String],
        base: &str,
        indent: usize,
        st: &InspectCycles,
    ) -> String {
        if output.is_empty() {
            return base.to_string();
        }
        self.render_braced(
            output,
            &format!("{base} "),
            base.chars().count(),
            indent,
            st,
        )
    }

    /// The layout decision itself; `lead` is the width charged for `prefix`.
    fn render_braced(
        &self,
        output: &[String],
        prefix: &str,
        lead: usize,
        indent: usize,
        st: &InspectCycles,
    ) -> String {
        // `sorted: true` orders the RENDERED entries, not the keys. Node sorts
        // the finished `key: value` strings (`output.sort()` in `formatRaw` for
        // the object shape), which is observably different from sorting keys
        // whenever a key needs quoting — `'b-b': 1` sorts under `'`, not `b`.
        // `assert`'s diff renderer depends on this: without it two objects
        // carrying the same properties in a different insertion order diffed as
        // a wholesale rewrite of every line instead of as equal.
        let sorted_output;
        let output = if inspect_sorted() {
            let mut v = output.to_vec();
            v.sort();
            sorted_output = v;
            &sorted_output[..]
        } else {
            output
        };
        let start = output.len() + indent + lead + 1 + 10;
        if self.may_compact(indent, st) && is_below_break_length(output, start) {
            return format!("{prefix}{{ {} }}", output.join(", "));
        }
        let pad = " ".repeat(indent);
        let sep = format!(",\n{pad}  ");
        format!("{prefix}{{\n{pad}  {}\n{pad}}}", output.join(&sep))
    }

    /// The `.name` of any callable (function/class/builtin/bound).
    pub fn callable_name(&self, v: &Value) -> String {
        // A user-set `.name` own property wins.
        if let Some(n) = self.fn_prop(v, "name") {
            return self.str_of(&n);
        }
        match self.get(v) {
            Some(JsObj::Func(f)) => self
                .funcs
                .get(f.def_id)
                .map(|d| d.name.clone())
                .unwrap_or_default(),
            Some(JsObj::Class(c)) => c.name.clone(),
            // Not the whole key: a builtin's `.name` is its last segment, and a
            // prototype thunk's key is `@proto:<Ctor>:<method>` — which has no
            // `.` at all, so this reported the internal spelling verbatim and
            // `console.log(Uint8Array.prototype.set)` printed
            // `[Function: @proto:TypedArray:set]`.
            Some(JsObj::Builtin(n)) => crate::builtins::builtin_name(n).to_string(),
            Some(JsObj::BoundFunc { target, .. }) => {
                format!("bound {}", self.callable_name(target))
            }
            Some(JsObj::BoundMethod { name, .. }) => name.clone(),
            _ => String::new(),
        }
    }

    // ── equality / comparison / arithmetic (numeric-hook + builtin paths) ──

    /// Strict equality (`===`): same type and same value, no coercion.
    pub fn strict_eq(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Undef, Value::Undef) => true,
            (Value::Bool(x), Value::Bool(y)) => x == y,
            (Value::Str(x), Value::Str(y)) => x == y,
            _ => {
                // Numbers (NaN !== NaN, +0 === -0).
                let an = matches!(a, Value::Int(_) | Value::Float(_));
                let bn = matches!(b, Value::Int(_) | Value::Float(_));
                if an && bn {
                    let x = self.to_number(a);
                    let y = self.to_number(b);
                    return x == y;
                }
                // BigInt === BigInt compares by value (each literal is a distinct
                // heap cell, so reference identity would be wrong). BigInt is never
                // `===` a Number (different types).
                if let (Some(x), Some(y)) = (self.as_bigint(a), self.as_bigint(b)) {
                    return x == y;
                }
                // Heap values.
                if let (Some(sa), Some(sb)) = (self.as_str(a), self.as_str(b)) {
                    return sa == sb;
                }
                let na = self.is_null(a);
                let nb = self.is_null(b);
                if na || nb {
                    return na && nb;
                }
                // A builtin namespace/constructor/prototype is a SINGLETON in JS
                // (`Math === Math`, `Array.prototype === Array.prototype`), but
                // every bare reference here allocates a fresh handle, so compare
                // those by name rather than by heap index.
                if let (Some(JsObj::Builtin(x)), Some(JsObj::Builtin(y))) =
                    (self.get(a), self.get(b))
                {
                    return builtin_identity(x) == builtin_identity(y);
                }
                // Reference identity for arrays/objects/functions.
                matches!((a, b), (Value::Obj(x), Value::Obj(y)) if x == y)
            }
        }
    }

    /// Whether `v` is `null` or `undefined`.
    pub fn is_nullish(&self, v: &Value) -> bool {
        matches!(v, Value::Undef) || self.is_null(v)
    }

    /// The ECMAScript "loose type" of `v` for the `==` algorithm: `"number"`,
    /// `"string"` (primitive or heap string), `"boolean"`, `"undefined"`,
    /// `"null"`, or `"object"` (array / plain object / function).
    fn js_type(&self, v: &Value) -> &'static str {
        match v {
            Value::Undef => "undefined",
            Value::Bool(_) => "boolean",
            Value::Int(_) | Value::Float(_) => "number",
            Value::Str(_) => "string",
            Value::Obj(_) => match self.get(v) {
                Some(JsObj::Str(_)) => "string",
                Some(JsObj::Null) => "null",
                Some(JsObj::BigInt(_)) => "bigint",
                _ => "object",
            },
            _ => "object",
        }
    }

    /// Loose equality (`==`) following the ECMAScript Abstract Equality Comparison.
    /// Objects reduce via `ToPrimitive` (which for our heap objects is always their
    /// string `toString`), so `[0] == "0"` is `true` (string compare of `"0"`) but
    /// `[0] == ""` is `false` — never a number coercion of the object.
    pub fn loose_eq(&self, a: &Value, b: &Value) -> bool {
        // Same type: identical to `===` (number==number, string==string, etc.).
        if self.strict_eq(a, b) {
            return true;
        }
        let ta = self.js_type(a);
        let tb = self.js_type(b);
        // null and undefined are loosely equal only to each other.
        if self.is_nullish(a) || self.is_nullish(b) {
            return self.is_nullish(a) && self.is_nullish(b);
        }
        // BigInt ⇄ (Number | String | Boolean | Object): compare mathematical
        // values (both-BigInt was already settled by the `strict_eq` above).
        if ta == "bigint" || tb == "bigint" {
            return self.bigint_loose_eq(a, b);
        }
        if ta == tb {
            // Same type but not strict-equal (and not nullish) ⇒ not equal.
            return false;
        }
        // number ⇄ string: compare as numbers.
        if (ta == "number" && tb == "string") || (ta == "string" && tb == "number") {
            return self.to_number(a) == self.to_number(b);
        }
        // boolean side coerces to number, then recompares.
        if ta == "boolean" {
            return self.loose_eq(&Value::Float(self.to_number(a)), b);
        }
        if tb == "boolean" {
            return self.loose_eq(a, &Value::Float(self.to_number(b)));
        }
        // object ⇄ (number|string): ToPrimitive the object (→ its string form),
        // then recompare as string==string or number==string.
        if ta == "object" && (tb == "number" || tb == "string") {
            let pa = self.str_of(a);
            return if tb == "string" {
                pa == self.str_of(b)
            } else {
                str_to_number(&pa) == self.to_number(b)
            };
        }
        if tb == "object" && (ta == "number" || ta == "string") {
            let pb = self.str_of(b);
            return if ta == "string" {
                self.str_of(a) == pb
            } else {
                self.to_number(a) == str_to_number(&pb)
            };
        }
        false
    }

    /// The numeric-hook arithmetic/relational fallback for non-native operands
    /// (called by fusevm when at least one operand isn't `Int`/`Float`).
    pub fn arith(&mut self, op: NumOp, a: &Value, b: &Value) -> Result<Value, String> {
        use NumOp::*;
        match op {
            Add => {
                // `+`: if either operand is a string, concatenate string forms;
                // otherwise numeric addition.
                let a_str = self.prefers_string(a);
                let b_str = self.prefers_string(b);
                if a_str || b_str {
                    // String concatenation wins even with a bigint operand
                    // (`1n + "x"` → `"1x"`).
                    let s = format!("{}{}", self.str_of(a), self.str_of(b));
                    Ok(self.new_str(s))
                } else if self.is_bigint_val(a) || self.is_bigint_val(b) {
                    self.bigint_arith(op, a, b)
                } else {
                    Ok(Value::Float(self.to_number(a) + self.to_number(b)))
                }
            }
            Sub | Mul | Div | Mod | Pow if self.is_bigint_val(a) || self.is_bigint_val(b) => {
                self.bigint_arith(op, a, b)
            }
            Sub => Ok(Value::Float(self.to_number(a) - self.to_number(b))),
            Mul => Ok(Value::Float(self.to_number(a) * self.to_number(b))),
            Div => Ok(Value::Float(self.to_number(a) / self.to_number(b))),
            Mod => Ok(Value::Float(js_mod(self.to_number(a), self.to_number(b)))),
            Pow => Ok(Value::Float(crate::builtins::js_pow(
                self.to_number(a),
                self.to_number(b),
            ))),
            Neg if self.is_bigint_val(a) => self.bigint_arith(op, a, b),
            Neg => Ok(Value::Float(-self.to_number(a))),
            Lt | Le | Gt | Ge => Ok(Value::Bool(self.relational(op, a, b))),
            Eq => Ok(Value::Bool(self.loose_eq(a, b))),
            Ne => Ok(Value::Bool(!self.loose_eq(a, b))),
        }
    }

    /// Whether `v`'s primitive (`ToPrimitive` with the default hint) is a string,
    /// which drives `+` toward concatenation. Primitive strings qualify, and so
    /// do heap objects whose default `ToPrimitive` is their (string) `toString`:
    /// arrays (`[1,2,3]+3 → "1,2,33"`), plain objects (`{}+[] → "[object Object]"`),
    /// and functions. `null`/`undefined`/`boolean`/`number` do not.
    fn prefers_string(&self, v: &Value) -> bool {
        match v {
            Value::Str(_) => true,
            // A BigInt's `ToPrimitive` is the bigint itself (numeric), NOT a string,
            // so `1n + 2n` is bigint addition, not concatenation. `null` has no
            // string primitive either.
            Value::Obj(_) => !matches!(
                self.get(v),
                Some(JsObj::Null) | Some(JsObj::BigInt(_)) | None
            ),
            _ => false,
        }
    }

    /// Relational comparison (`< <= > >=`) with JS coercion: string/string is
    /// lexicographic, otherwise numeric (NaN yields false).
    fn relational(&self, op: NumOp, a: &Value, b: &Value) -> bool {
        use std::cmp::Ordering;
        let ord = if let (Some(x), Some(y)) = (self.as_bigint(a), self.as_bigint(b)) {
            // BigInt < BigInt: exact (no f64 precision loss for large magnitudes).
            x.cmp(&y)
        } else if let (Some(x), Some(y)) = (self.as_str(a), self.as_str(b)) {
            // 7.2.13 IsLessThan compares CODE UNITS, which is not Rust's `str`
            // order once an astral character meets a BMP one — see `utf16`.
            crate::utf16::cmp_units(&x, &y)
        } else {
            let x = self.to_number(a);
            let y = self.to_number(b);
            match x.partial_cmp(&y) {
                Some(o) => o,
                None => return false, // NaN operand
            }
        };
        match op {
            NumOp::Lt => ord == Ordering::Less,
            NumOp::Le => ord != Ordering::Greater,
            NumOp::Gt => ord == Ordering::Greater,
            NumOp::Ge => ord != Ordering::Less,
            _ => false,
        }
    }

    /// Bitwise/shift ops with JS ToInt32/ToUint32 semantics — or true
    /// arbitrary-width BigInt bitwise when both operands are BigInt (mixing a
    /// BigInt with a Number throws, matching Node).
    pub fn bitwise(&mut self, tag: i64, a: &Value, b: &Value) -> Result<Value, String> {
        if self.is_bigint_val(a) || self.is_bigint_val(b) {
            return self.bigint_bitwise(tag, a, b);
        }
        let x = to_int32(self.to_number(a));
        let y = to_int32(self.to_number(b));
        let r: i64 = match tag {
            binop::BITAND => (x & y) as i64,
            binop::BITOR => (x | y) as i64,
            binop::BITXOR => (x ^ y) as i64,
            binop::SHL => (x.wrapping_shl((y as u32) & 31)) as i64,
            binop::SHR => (x >> ((y as u32) & 31)) as i64,
            binop::USHR => (to_uint32(self.to_number(a)) >> ((y as u32) & 31)) as i64,
            _ => 0,
        };
        Ok(Value::Float(r as f64))
    }

    // ── BigInt operations ────────────────────────────────────────────────────
    /// Whether `v` is a heap `BigInt`.
    pub fn is_bigint_val(&self, v: &Value) -> bool {
        matches!(self.get(v), Some(JsObj::BigInt(_)))
    }
    /// The `BigInt` value of `v` (a heap bigint), else `None`.
    pub fn as_bigint(&self, v: &Value) -> Option<num_bigint::BigInt> {
        match self.get(v) {
            Some(JsObj::BigInt(b)) => Some(b.clone()),
            _ => None,
        }
    }
    /// Allocate a heap `BigInt`.
    pub fn new_bigint(&mut self, b: num_bigint::BigInt) -> Value {
        self.alloc(JsObj::BigInt(b))
    }

    /// BigInt arithmetic (`+ - * / % **`, unary `-`). Requires BOTH operands to be
    /// BigInt for a binary op; mixing a BigInt with a Number throws the exact Node
    /// `TypeError` (a string operand is handled as concatenation before we get
    /// here). Division/`%` truncate toward zero; `**` needs a non-negative
    /// exponent.
    fn bigint_arith(&mut self, op: NumOp, a: &Value, b: &Value) -> Result<Value, String> {
        use num_traits::{Signed, Zero};
        use NumOp::*;
        if op == Neg {
            let x = self.as_bigint(a).expect("bigint_arith Neg on non-bigint");
            return Ok(self.new_bigint(-x));
        }
        let (x, y) = match (self.as_bigint(a), self.as_bigint(b)) {
            (Some(x), Some(y)) => (x, y),
            // Exactly one side is a BigInt → the other is a Number/Boolean: illegal.
            _ => {
                return Err(type_error(
                    "Cannot mix BigInt and other types, use explicit conversions",
                ))
            }
        };
        let r = match op {
            Add => x + y,
            Sub => x - y,
            Mul => x * y,
            Div => {
                if y.is_zero() {
                    return Err("RangeError: Division by zero".into());
                }
                x / y // truncates toward zero (matches JS BigInt division)
            }
            Mod => {
                if y.is_zero() {
                    return Err("RangeError: Division by zero".into());
                }
                x % y // sign follows the dividend (truncated), like JS
            }
            Pow => {
                if y.is_negative() {
                    return Err("RangeError: Exponent must be positive".into());
                }
                let exp = num_traits::ToPrimitive::to_u32(&y)
                    .ok_or_else(|| "RangeError: Maximum BigInt size exceeded".to_string())?;
                num_traits::Pow::pow(x, exp)
            }
            _ => return Err(type_error("unsupported BigInt operation")),
        };
        Ok(self.new_bigint(r))
    }

    /// BigInt bitwise (`& | ^ << >>`); `>>>` has no BigInt form. Both operands must
    /// be BigInt (mixing throws).
    fn bigint_bitwise(&mut self, tag: i64, a: &Value, b: &Value) -> Result<Value, String> {
        let (x, y) = match (self.as_bigint(a), self.as_bigint(b)) {
            (Some(x), Some(y)) => (x, y),
            _ => {
                return Err(type_error(
                    "Cannot mix BigInt and other types, use explicit conversions",
                ))
            }
        };
        let r = match tag {
            binop::BITAND => x & y,
            binop::BITOR => x | y,
            binop::BITXOR => x ^ y,
            binop::SHL => {
                let n = num_traits::ToPrimitive::to_i64(&y).unwrap_or(0);
                if n >= 0 {
                    x << (n as usize)
                } else {
                    x >> ((-n) as usize)
                }
            }
            binop::SHR => {
                let n = num_traits::ToPrimitive::to_i64(&y).unwrap_or(0);
                if n >= 0 {
                    x >> (n as usize)
                } else {
                    x << ((-n) as usize)
                }
            }
            binop::USHR => {
                return Err(type_error(
                    "BigInts have no unsigned right shift, use >> instead",
                ))
            }
            _ => return Err(type_error("unsupported BigInt operation")),
        };
        Ok(self.new_bigint(r))
    }

    /// BigInt ⇄ (Number | Boolean | String | Object) loose equality (`==`). Both
    /// being BigInt was already handled by `strict_eq`.
    fn bigint_loose_eq(&self, a: &Value, b: &Value) -> bool {
        // Order so `big` is the BigInt side and `other` the counterpart.
        let (big, other) = match (self.as_bigint(a), self.as_bigint(b)) {
            (Some(x), _) => (x, b),
            (_, Some(y)) => (y, a),
            _ => return false,
        };
        match other {
            Value::Bool(bo) => big == num_bigint::BigInt::from(*bo as i64),
            Value::Int(n) => big == num_bigint::BigInt::from(*n),
            Value::Float(f) => {
                // Equal only when the float is an integer with the same value.
                if !f.is_finite() || f.fract() != 0.0 {
                    return false;
                }
                bigint_to_f64(&big) == *f
            }
            Value::Str(s) => match parse_bigint_str(s) {
                Some(bs) => big == bs,
                None => false,
            },
            Value::Obj(_) => match self.get(other) {
                // A heap string parses like a primitive string.
                Some(JsObj::Str(s)) => parse_bigint_str(s).map(|bs| big == bs).unwrap_or(false),
                _ => {
                    // Other objects reduce via ToPrimitive (their string form).
                    let s = self.str_of(other);
                    parse_bigint_str(&s).map(|bs| big == bs).unwrap_or(false)
                }
            },
            _ => false,
        }
    }
}

/// Parse a string to a BigInt under JS `StringToBigInt` rules: trimmed, empty →
/// `0n`, decimal or `0x`/`0o`/`0b` prefixed; any junk → `None`.
pub fn parse_bigint_str(s: &str) -> Option<num_bigint::BigInt> {
    let t = crate::utf16::js_trim(s);
    if t.is_empty() {
        return Some(num_bigint::BigInt::from(0));
    }
    let (radix, digits) = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        (16, h)
    } else if let Some(o) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        (8, o)
    } else if let Some(bb) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        (2, bb)
    } else {
        (10, t)
    };
    num_bigint::BigInt::parse_bytes(digits.as_bytes(), radix)
}

/// Coerce a BigInt to `f64` (for `Number(bigint)` and mixed relational compares);
/// out-of-range magnitudes become ±Infinity, matching Node.
pub fn bigint_to_f64(b: &num_bigint::BigInt) -> f64 {
    num_traits::ToPrimitive::to_f64(b).unwrap_or_else(|| {
        if num_traits::Signed::is_negative(b) {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        }
    })
}

/// JS `%` remainder (sign follows the dividend; matches `f64::rem`).
fn js_mod(a: f64, b: f64) -> f64 {
    a % b
}

/// Cycle bookkeeping for one `util.inspect` render.
///
/// `seen` is the chain of objects currently being rendered (an entry appearing
/// twice is a back-edge), and `refs` records every object a back-edge pointed
/// at, in first-encountered order — its position + 1 is the `*N` id Node prints
/// in `[Circular *N]` / `<ref *N>`.
/// How an array-shaped group is laid out, beyond its entries themselves.
#[derive(Clone, Copy)]
struct ArrayLayout<'a> {
    /// Extra own properties follow the elements, which suppresses grid grouping.
    has_props: bool,
    /// `output`'s last entry is the `... N more items` tail rather than a real
    /// element, so the grid must not size a column to it.
    has_tail: bool,
    /// A constructor tag printed before the brackets, with a trailing space
    /// (`"Uint8Array(3) "`), or empty for a plain array.
    base: &'a str,
}

#[derive(Default)]
struct InspectCycles {
    seen: Vec<Value>,
    refs: Vec<Value>,
    /// The indent level of the value most recently EXPANDED — node's
    /// `ctx.currentDepth`. `reduceToSingleString` puts a group on one line only
    /// while `currentDepth - thisDepth < compact`, so without it a deeply
    /// nested object printed on one line where node breaks the outer levels.
    deepest: usize,
}

impl InspectCycles {
    /// Record `v` as a cycle target (idempotent) and return its 1-based id.
    fn mark(&mut self, h: &JsHost, v: &Value) -> usize {
        if let Some(id) = self.id_of(h, v) {
            return id;
        }
        self.refs.push(v.clone());
        self.refs.len()
    }

    /// The `*N` id already assigned to `v`, if any.
    fn id_of(&self, h: &JsHost, v: &Value) -> Option<usize> {
        self.refs
            .iter()
            .position(|p| h.strict_eq(p, v))
            .map(|i| i + 1)
    }
}

thread_local! {
    /// The active `util.inspect` `depth` (nesting levels shown before collapsing
    /// to `[Object]`/`[Array]`). Node's default is 2; `util.inspect(v,{depth:N})`
    /// overrides it for one call, `console.log`/`util.format` use the default.
    /// Signed, because `util.inspect(v, { depth: -1 })` is legal and means
    /// "already past the limit" — everything collapses to `[Object]` at the top
    /// level. Held as `usize` it read as an enormous depth and expanded fully.
    static INSPECT_MAX_DEPTH: std::cell::Cell<i64> = const { std::cell::Cell::new(2) };

    /// `util.inspect`'s `compact` option. Node's default is the NUMBER 3: a
    /// group is put on one line only when the subtree below it is shallower
    /// than this. `compact: false` is held as 0, which no subtree depth is
    /// below, so every group breaks — which is exactly what node does.
    static INSPECT_COMPACT: std::cell::Cell<i64> = const { std::cell::Cell::new(DEFAULT_COMPACT) };

    /// `util.inspect`'s `breakLength`. Node's default is 128, but `util.inspect`
    /// itself passes 80.
    static INSPECT_BREAK_LENGTH: std::cell::Cell<usize> = const { std::cell::Cell::new(80) };

    /// `util.inspect`'s `sorted` option: emit an object's own keys in code-unit
    /// order instead of insertion order. Off by default. `assert`'s diff renderer
    /// turns it on so that two objects built with the same keys in a different
    /// order diff as equal rather than as a wholesale rewrite.
    static INSPECT_SORTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };

    /// `util.inspect`'s `maxArrayLength`: how many entries are formatted before
    /// the rest collapse into `... N more items`. Node's default is 100;
    /// `Infinity`/`null` means "all", held here as `usize::MAX`.
    static INSPECT_MAX_ARRAY_LENGTH: std::cell::Cell<usize> = const { std::cell::Cell::new(DEFAULT_MAX_ARRAY_LENGTH) };

    /// `util.inspect`'s `customInspect` option: whether a value's own
    /// `[util.inspect.custom]` rendering is used. On by default; `assert` turns
    /// it off so a diff shows an object's real structure rather than whatever
    /// summary it prefers to print.
    static INSPECT_CUSTOM: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };

    /// `util.inspect`'s `showHidden`: reveal the non-enumerable slots a value
    /// carries — an array's `length`, a typed array's element width and window
    /// onto its backing store. Off by default; `util.format`'s `%o` turns it on.
    static INSPECT_SHOW_HIDDEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };

    /// `util.inspect`'s `numericSeparator`: group digits with `_`.
    static INSPECT_NUMERIC_SEPARATOR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };

    /// `util.inspect`'s `maxStringLength` (UTF-16 units shown before the
    /// `... N more characters` trailer). Node's default is 10000.
    static INSPECT_MAX_STRING_LENGTH: std::cell::Cell<usize> = const { std::cell::Cell::new(DEFAULT_MAX_STRING_LENGTH) };

    /// `util.inspect`'s `showProxy`: render a Proxy as `Proxy [ target, handler ]`.
    static INSPECT_SHOW_PROXY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Node's default `maxStringLength`.
pub(crate) const DEFAULT_MAX_STRING_LENGTH: usize = 10000;

/// Set the `util.inspect` `numericSeparator` option for the next render.
pub fn set_inspect_numeric_separator(s: bool) {
    INSPECT_NUMERIC_SEPARATOR.with(|x| x.set(s));
}

fn inspect_numeric_separator() -> bool {
    INSPECT_NUMERIC_SEPARATOR.with(|x| x.get())
}

/// Set the `util.inspect` `maxStringLength` for the next render.
pub fn set_inspect_max_string_length(n: usize) {
    INSPECT_MAX_STRING_LENGTH.with(|x| x.set(n));
}

fn inspect_max_string_length() -> usize {
    INSPECT_MAX_STRING_LENGTH.with(|x| x.get())
}

/// Set the `util.inspect` `showProxy` option for the next render.
pub fn set_inspect_show_proxy(s: bool) {
    INSPECT_SHOW_PROXY.with(|x| x.set(s));
}

pub(crate) fn inspect_show_proxy() -> bool {
    INSPECT_SHOW_PROXY.with(|x| x.get())
}

/// Node's `formatNumber` under `numericSeparator`: `_` every three digits,
/// counted from the decimal point outward on both sides. An exponential or
/// non-finite form is left alone.
fn numeric_separated(s: &str) -> String {
    if s.contains('e') || s.contains('N') || s.contains('I') {
        return s.to_string();
    }
    let (sign, digits) = match s.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", s),
    };
    let (int, frac) = match digits.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (digits, None),
    };
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push('_');
        }
        grouped.push(c);
    }
    if let Some(f) = frac {
        grouped.push('.');
        let chars: Vec<char> = f.chars().collect();
        for (i, chunk) in chars.chunks(3).enumerate() {
            if i > 0 {
                grouped.push('_');
            }
            grouped.extend(chunk);
        }
    }
    format!("{sign}{grouped}")
}

/// A number as `util.inspect` prints it: `-0` kept, digits grouped under
/// `numericSeparator`.
fn inspect_number(s: String) -> String {
    if inspect_numeric_separator() {
        numeric_separated(&s)
    } else {
        s
    }
}

/// A quoted string as `util.inspect` prints it, cut to `maxStringLength` UTF-16
/// units with node's `... N more characters` trailer.
fn inspect_string(s: &str) -> String {
    let max = inspect_max_string_length();
    let units = crate::utf16::Units::of(s);
    if units.len() <= max {
        return quote_str(s);
    }
    let rest = units.len() - max;
    let plural = if rest == 1 { "" } else { "s" };
    format!(
        "{}... {rest} more character{plural}",
        quote_str(&units.slice(0, max))
    )
}

/// Set the `util.inspect` `showHidden` option for the next render.
pub fn set_inspect_show_hidden(s: bool) {
    INSPECT_SHOW_HIDDEN.with(|x| x.set(s));
}

pub(crate) fn inspect_show_hidden() -> bool {
    INSPECT_SHOW_HIDDEN.with(|x| x.get())
}

/// Set the `util.inspect` `customInspect` option for the next render.
pub fn set_inspect_custom(c: bool) {
    INSPECT_CUSTOM.with(|x| x.set(c));
}

pub(crate) fn inspect_custom() -> bool {
    INSPECT_CUSTOM.with(|x| x.get())
}

/// Set the `util.inspect` `sorted` option for the next render.
pub fn set_inspect_sorted(s: bool) {
    INSPECT_SORTED.with(|x| x.set(s));
}

pub(crate) fn inspect_sorted() -> bool {
    INSPECT_SORTED.with(|x| x.get())
}

/// Set the `util.inspect` `maxArrayLength` for the next render.
pub fn set_inspect_max_array_length(n: usize) {
    INSPECT_MAX_ARRAY_LENGTH.with(|x| x.set(n));
}

pub(crate) fn inspect_max_array_length() -> usize {
    INSPECT_MAX_ARRAY_LENGTH.with(|x| x.get())
}

/// Set the `util.inspect` `compact` option for the next render (0 for `false`).
pub fn set_inspect_compact(c: i64) {
    INSPECT_COMPACT.with(|x| x.set(c));
}

/// Set the `util.inspect` `breakLength` for the next render.
pub fn set_inspect_break_length(n: usize) {
    INSPECT_BREAK_LENGTH.with(|x| x.set(n));
}

pub(crate) fn inspect_compact() -> i64 {
    INSPECT_COMPACT.with(|x| x.get())
}

/// The options of the render in progress. A custom inspect method that calls
/// `util.inspect` sets and then resets them, so they are put back around it.
struct InspectOptions {
    depth: i64,
    compact: i64,
    break_length: usize,
    sorted: bool,
    max_array_length: usize,
    custom: bool,
    getters: u8,
    numeric_separator: bool,
    show_proxy: bool,
    max_string_length: usize,
    show_hidden: bool,
}

impl InspectOptions {
    fn current() -> InspectOptions {
        InspectOptions {
            depth: inspect_max_depth(),
            compact: inspect_compact(),
            break_length: break_length(),
            sorted: inspect_sorted(),
            max_array_length: inspect_max_array_length(),
            custom: inspect_custom(),
            getters: INSPECT_GETTERS.with(|x| x.get()),
            numeric_separator: INSPECT_NUMERIC_SEPARATOR.with(|x| x.get()),
            show_proxy: INSPECT_SHOW_PROXY.with(|x| x.get()),
            max_string_length: INSPECT_MAX_STRING_LENGTH.with(|x| x.get()),
            show_hidden: inspect_show_hidden(),
        }
    }

    fn apply(&self) {
        set_inspect_max_depth(self.depth);
        set_inspect_compact(self.compact);
        set_inspect_break_length(self.break_length);
        set_inspect_sorted(self.sorted);
        set_inspect_max_array_length(self.max_array_length);
        set_inspect_custom(self.custom);
        set_inspect_getters(self.getters);
        set_inspect_numeric_separator(self.numeric_separator);
        set_inspect_show_proxy(self.show_proxy);
        set_inspect_max_string_length(self.max_string_length);
        set_inspect_show_hidden(self.show_hidden);
    }
}

/// Set the `util.inspect` depth for the next render (restore to 2 after).
pub fn set_inspect_max_depth(d: i64) {
    INSPECT_MAX_DEPTH.with(|c| c.set(d));
}
/// Twice the configured depth, which is what the inspect walk compares its
/// indent against. Saturating, because `util.inspect(x, { depth: null })` and
/// `{ depth: Infinity }` both set the depth to `usize::MAX`, and doubling that
/// overflowed and panicked the process — an abort no script could catch.
fn inspect_indent_limit() -> i64 {
    inspect_max_depth().saturating_mul(2)
}

pub(crate) fn inspect_max_depth() -> i64 {
    INSPECT_MAX_DEPTH.with(|c| c.get())
}

/// ECMA-262 `ToInt32` (7.1.6): truncate toward zero, reduce modulo 2^32, then
/// reinterpret as signed.
///
/// The reduction has to happen in `f64`, not by casting through `i64`. Rust
/// saturates an out-of-range float-to-int cast, so `1e300 as i64` is `i64::MAX`
/// and `1e300 | 0` came out `-1` where every engine says `0`; the same
/// saturation made `1e300 >>> 0` report `4294967295`. `rem_euclid` on a
/// power-of-two modulus is exact for every finite double, so this is the whole
/// fix — and it is the form `Math.clz32` already used.
pub(crate) fn to_int32(f: f64) -> i32 {
    to_uint32(f) as i32
}
pub(crate) fn to_uint32(f: f64) -> u32 {
    if !f.is_finite() {
        return 0;
    }
    f.trunc().rem_euclid(4294967296.0) as u32
}

/// The value of a run of digits in `radix` (2..=36), the way V8 computes it —
/// which is exact for decimal and the power-of-two radixes and deliberately
/// approximate for the rest, so a faithful result needs V8's own algorithm:
///
/// * radix 10: the correctly rounded decimal value;
/// * radix 2, 4, 8, 16, 32 (`InternalStringToIntDouble`): the digits are
///   accumulated into 53 bits and the dropped tail rounds half to even;
/// * any other radix (`HandleGenericCase`): 32-bit multiply-and-add over the
///   longest part that fits, parts combined in a double. 19.2.5 allows an
///   implementation-approximated value there, and `parseInt('…', 36)` of a long
///   string differs in the last digit between algorithms.
///
/// The caller passes only valid digits for `radix`.
pub(crate) fn digits_to_number(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    if radix == 10 {
        return digits.parse::<f64>().unwrap_or(f64::NAN);
    }
    let ds: Vec<u32> = digits
        .chars()
        .map(|c| c.to_digit(radix).unwrap_or(0))
        .collect();
    if radix.is_power_of_two() {
        let log2 = radix.trailing_zeros();
        let mut number: u64 = 0;
        let mut exponent: i32 = 0;
        let mut i = 0;
        while i < ds.len() {
            number = number * u64::from(radix) + u64::from(ds[i]);
            let mut overflow = number >> 53;
            if overflow != 0 {
                // The value no longer fits 53 bits: drop the low bits and round
                // them half to even, counting every further digit as exponent.
                let mut overflow_bits = 1;
                while overflow > 1 {
                    overflow_bits += 1;
                    overflow >>= 1;
                }
                let dropped = number & ((1u64 << overflow_bits) - 1);
                number >>= overflow_bits;
                exponent = overflow_bits;
                let mut zero_tail = true;
                i += 1;
                while i < ds.len() {
                    exponent += log2 as i32;
                    zero_tail = zero_tail && ds[i] == 0;
                    i += 1;
                }
                let middle = 1u64 << (overflow_bits - 1);
                if dropped > middle || (dropped == middle && (number & 1 != 0 || !zero_tail)) {
                    number += 1;
                }
                if number & (1u64 << 53) != 0 {
                    exponent += 1;
                    number >>= 1;
                }
                break;
            }
            i += 1;
        }
        return number as f64 * 2f64.powi(exponent);
    }
    // Leading zeros are skipped first, which moves where the parts begin.
    let mut result = 0.0f64;
    let mut i = ds.iter().take_while(|&&d| d == 0).count();
    const MAX_MULTIPLIER: u32 = 0xFFFF_FFFF / 36;
    while i < ds.len() {
        let (mut part, mut multiplier) = (0u32, 1u32);
        while i < ds.len() {
            let m = multiplier * radix;
            if m > MAX_MULTIPLIER {
                break;
            }
            part = part * radix + ds[i];
            multiplier = m;
            i += 1;
        }
        // One fused multiply-add per part: the reference build contracts
        // `result * multiplier + part`, which rounds once rather than twice
        // (see `crate::ieee754` on contraction).
        result = result.mul_add(f64::from(multiplier), f64::from(part));
    }
    result
}

/// `StringNumericLiteral` (7.1.4.1.1) decimal grammar: `Infinity`, or digits
/// with an optional fraction and exponent — what Rust's own float parser
/// accepts a superset of (`inf`, `nan`, `infinity`, any case).
fn is_decimal_numeric_literal(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        i = 1;
    }
    if &s[i..] == "Infinity" {
        return true;
    }
    let int_start = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let mut digits = i - int_start;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        digits += i - frac_start;
    }
    if digits == 0 {
        return false;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == b.len()
}

/// Parse a string in numeric context (`ToNumber`): trimmed, empty -> 0.
fn str_to_number(s: &str) -> f64 {
    let t = crate::utf16::js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    // A radix prefix takes no sign and at least one digit, any length.
    for (prefixes, radix) in [(["0x", "0X"], 16), (["0o", "0O"], 8), (["0b", "0B"], 2)] {
        if let Some(digits) = prefixes.iter().find_map(|p| t.strip_prefix(p)) {
            return if !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix)) {
                digits_to_number(digits, radix)
            } else {
                f64::NAN
            };
        }
    }
    if !is_decimal_numeric_literal(t) {
        return f64::NAN;
    }
    match t {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ => t.parse::<f64>().unwrap_or(f64::NAN),
    }
}

// ── `[util.inspect.custom]` ──────────────────────────────────────────────────
//
// The inspect walk runs under an immutable host borrow and cannot call into
// JS, so an object's own `[util.inspect.custom](depth, options, inspect)` is
// run in a PRE-PASS over the same subtree the walk will render, and the walk
// substitutes each answer: a string is printed verbatim (its newlines indented
// to the current level, as node's `formatValue` does), anything else is
// rendered in the object's place. A method that returns the receiver itself
// leaves it to the ordinary rendering.

/// What a custom inspect method answered for one object.
#[derive(Clone)]
enum CustomRender {
    Text(String),
    Value(Value),
}

/// An accessor as the generic object arm shows it: its label, and under the
/// `getters` option what reading it produced (a value, or the thrown error's
/// text).
type AccessorShown = (&'static str, Option<Result<Value, Value>>);

thread_local! {
    static CUSTOM_RENDERS: RefCell<HashMap<u32, CustomRender>> = RefCell::new(HashMap::new());
    /// The stand-in object for each module namespace in the current render.
    static NAMESPACE_SNAPSHOTS: RefCell<HashMap<String, Value>> = RefCell::new(HashMap::new());
    /// `getters`: the value each own getter returned, keyed by object and key.
    static GETTER_RENDERS: RefCell<HashMap<(u32, String), Result<Value, Value>>> = RefCell::new(HashMap::new());
    /// `util.inspect`'s `getters` option: 0 off, 1 every getter, 2 only
    /// getters without a setter (`'get'`), 3 only those with one (`'set'`).
    static INSPECT_GETTERS: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// Set the `util.inspect` `getters` option for the next render.
pub fn set_inspect_getters(g: u8) {
    INSPECT_GETTERS.with(|x| x.set(g));
}

fn getter_render(v: &Value, key: &str) -> Option<Result<Value, Value>> {
    let Value::Obj(id) = v else { return None };
    GETTER_RENDERS.with(|m| m.borrow().get(&(*id, key.to_string())).cloned())
}

fn custom_render(v: &Value) -> Option<CustomRender> {
    let Value::Obj(id) = v else { return None };
    CUSTOM_RENDERS.with(|m| m.borrow().get(id).cloned())
}

/// `h.inspect(v)` with every `[util.inspect.custom]` method in the rendered
/// subtree run first. The entry point for every JS-facing render
/// (`util.inspect`, `console.log`, `util.format`).
pub fn inspect_js(v: &Value) -> Result<String, String> {
    with_custom_renders(v, |h| h.inspect(v))
}

/// [`inspect_js`] for `console.log`'s argument form: a bare string prints raw.
pub fn console_format_js(v: &Value) -> Result<String, String> {
    with_custom_renders(v, |h| h.console_format(v))
}

fn with_custom_renders(
    v: &Value,
    render: impl FnOnce(&JsHost) -> String,
) -> Result<String, String> {
    // A custom method may itself call `inspect`, so the outer render's
    // answers are set aside and restored rather than shared.
    let saved = CUSTOM_RENDERS.with(|m| std::mem::take(&mut *m.borrow_mut()));
    let saved_getters = GETTER_RENDERS.with(|m| std::mem::take(&mut *m.borrow_mut()));
    let saved_snaps = NAMESPACE_SNAPSHOTS.with(|m| std::mem::take(&mut *m.borrow_mut()));
    let mut seen = HashSet::new();
    let mut ctx = None;
    let r = collect_custom_renders(v, 0, &mut seen, &mut ctx);
    let out = r.map(|()| with_host(|h| render(h)));
    CUSTOM_RENDERS.with(|m| *m.borrow_mut() = saved);
    GETTER_RENDERS.with(|m| *m.borrow_mut() = saved_getters);
    NAMESPACE_SNAPSHOTS.with(|m| *m.borrow_mut() = saved_snaps);
    out
}

/// The text node prints for a getter that threw: the error's `stack`, or the
/// value itself when it has none.
fn uncaught_text(msg: &str) -> String {
    let err = with_host(|h| h.exc.take())
        .unwrap_or_else(|| with_host(|h| crate::builtins::synth_error(h, msg)));
    match crate::builtins::get_property(&err, "stack") {
        Ok(s) if with_host(|h| h.type_of(&s) == "string") => with_host(|h| h.str_of(&s)),
        _ => with_host(|h| h.str_of(&err)),
    }
}

/// Inspect depths from here up print without limit: `Infinity`, and one above
/// it `null`, which a custom inspect method can tell apart.
pub const UNLIMITED_DEPTH: i64 = i64::MAX - 1;

/// An inspect depth as the number (or `null`) a script gave for it.
fn depth_value(h: &JsHost, depth: i64) -> Value {
    match depth {
        i64::MAX => h.null(),
        UNLIMITED_DEPTH => Value::Float(f64::INFINITY),
        n => Value::Float(n as f64),
    }
}

/// Whether `v` is the `prototype` of its own `constructor` property.
fn is_constructor_prototype(v: &Value) -> Result<bool, String> {
    let Some(ctor) = with_host(|h| match h.get(v) {
        Some(JsObj::Object(p)) => p.get("constructor").cloned(),
        _ => None,
    }) else {
        return Ok(false);
    };
    Ok(with_host(|h| is_callable(h, &ctor))
        && crate::builtins::get_property(&ctor, "prototype")? == *v)
}

/// The `(options, inspect)` arguments node passes a custom method, built once
/// per render: its user options with a colourless `stylize`, and `util.inspect`.
fn custom_inspect_args() -> Result<(Value, Value), String> {
    let stylize = crate::eval_internal("(function stylizeNoColor(str) { return str; })")?;
    let depth = inspect_max_depth();
    let opts = with_host(|h| {
        let max_array = inspect_max_array_length();
        let mut m: IndexMap<String, Value> = IndexMap::new();
        m.insert("stylize".into(), stylize);
        m.insert("showHidden".into(), Value::Bool(inspect_show_hidden()));
        m.insert("depth".into(), depth_value(h, depth));
        m.insert("colors".into(), Value::Bool(false));
        m.insert("customInspect".into(), Value::Bool(true));
        m.insert("showProxy".into(), Value::Bool(false));
        m.insert(
            "maxArrayLength".into(),
            if max_array == usize::MAX {
                Value::Float(f64::INFINITY)
            } else {
                Value::Float(max_array as f64)
            },
        );
        m.insert("maxStringLength".into(), Value::Float(10000.0));
        let bl = break_length();
        m.insert(
            "breakLength".into(),
            if bl == usize::MAX {
                Value::Float(f64::INFINITY)
            } else {
                Value::Float(bl as f64)
            },
        );
        let compact = inspect_compact();
        m.insert(
            "compact".into(),
            match compact {
                0 => Value::Bool(false),
                i64::MAX => Value::Bool(true),
                n => Value::Float(n as f64),
            },
        );
        m.insert("sorted".into(), Value::Bool(inspect_sorted()));
        m.insert("getters".into(), Value::Bool(false));
        m.insert("numericSeparator".into(), Value::Bool(false));
        h.new_object(m)
    });
    let inspect = with_host(|h| h.alloc(JsObj::Builtin("util.inspect".into())));
    Ok((opts, inspect))
}

/// The stand-in `util.inspect` renders for the module namespace object `ns`:
/// a null-prototype object of its exports in `[[Exports]]` order, tagged so the
/// render prefixes it `[Module: null prototype]`. A binding that is not yet
/// initialized renders as `<uninitialized>`.
fn esm_namespace_snapshot(ns: &Value) -> Result<Value, String> {
    // The export names are the proxy target's string keys. They are read off
    // the target rather than through `Object.keys`, whose [[GetOwnProperty]]
    // reads each value and so throws for a binding still in its dead zone.
    let keys: Vec<String> = with_host(|h| {
        let target = match h.get(ns) {
            Some(JsObj::Proxy { target, .. }) => target.clone(),
            _ => return Vec::new(),
        };
        match h.get(&target) {
            Some(JsObj::Object(p)) => p.keys().filter(|k| !k.starts_with("@@")).cloned().collect(),
            _ => Vec::new(),
        }
    });
    let mut props = IndexMap::new();
    for k in keys {
        let val = match crate::builtins::get_property(ns, &k) {
            Ok(v) => v,
            Err(_) => {
                with_host(|h| h.exc = None);
                let marker = with_host(|h| h.new_object(IndexMap::new()));
                if let Value::Obj(i) = marker {
                    CUSTOM_RENDERS.with(|m| {
                        m.borrow_mut()
                            .insert(i, CustomRender::Text("<uninitialized>".into()))
                    });
                }
                marker
            }
        };
        props.insert(k, val);
    }
    props.insert(ESM_NAMESPACE_SNAPSHOT.to_string(), Value::Bool(true));
    Ok(with_host(|h| {
        let snap = h.new_object(props);
        let null = h.null();
        h.set_proto(&snap, null);
        snap
    }))
}

/// Hidden slot marking an [`esm_namespace_snapshot`].
const ESM_NAMESPACE_SNAPSHOT: &str = "@@esmNamespaceSnapshot";

/// Walk what the render will expand from `v` at nesting `level`, running each
/// custom inspect method found and recording its answer.
/// The plain-object stand-in for module namespace `ns` in one render: its
/// enumerable keys (`namespace_keys`, node's order) and their values.
fn namespace_snapshot(ns: &str) -> Value {
    if let Some(s) = NAMESPACE_SNAPSHOTS.with(|m| m.borrow().get(ns).cloned()) {
        return s;
    }
    let snap = with_host(|h| h.new_object(IndexMap::new()));
    NAMESPACE_SNAPSHOTS.with(|m| m.borrow_mut().insert(ns.to_string(), snap.clone()));
    for k in crate::stdlib::namespace_keys(ns) {
        // An export node defines as an accessor renders as `[Getter]` (or
        // `[Getter/Setter]`), so the stand-in carries the accessor itself.
        if let Some(row) = crate::builtins::core_accessor_export(ns, &k) {
            let (get, set) = crate::builtins::core_accessor_functions(row);
            with_host(|h| h.set_accessor(&snap, &k, Some(get), set));
            continue;
        }
        let val = crate::builtins::namespace_property(ns, &k);
        with_host(|h| {
            if let Some(JsObj::Object(p)) = h.get_mut(&snap) {
                p.insert(k, val);
            }
        });
    }
    snap
}

fn collect_custom_renders(
    v: &Value,
    level: i64,
    seen: &mut HashSet<u32>,
    ctx: &mut Option<(Value, Value)>,
) -> Result<(), String> {
    let Value::Obj(id) = v else { return Ok(()) };
    if !seen.insert(*id) {
        return Ok(());
    }
    // An ES module namespace object is not a proxy to `util.inspect`: node
    // prints `[Module: null prototype] { … }` with each export's CURRENT value,
    // and `<uninitialized>` for a binding still in its dead zone. The values
    // need the getters run, so a snapshot is rendered in its place.
    if crate::esm::is_namespace(v) {
        let snap = esm_namespace_snapshot(v)?;
        CUSTOM_RENDERS.with(|m| {
            m.borrow_mut()
                .insert(*id, CustomRender::Value(snap.clone()))
        });
        return collect_custom_renders(&snap, level, seen, ctx);
    }
    let skip = with_host(|h| is_primitive(h, v) || matches!(h.get(v), Some(JsObj::Proxy { .. })));
    if skip {
        return Ok(());
    }
    let key = with_host(|h| {
        let sym = h.symbol_for("nodejs.util.inspect.custom");
        h.property_key(&sym)
    });
    let mut method = Value::Undef;
    // Node's own prototypes carry the hook too, so it is filtered out for them:
    // `value.constructor.prototype === value`.
    if inspect_custom() && !is_constructor_prototype(v)? {
        method = crate::builtins::get_property(v, &key)?;
        if let (Value::Undef, Some(tag)) = (&method, crate::stdlib::native_tag(v)) {
            if crate::stdlib::instance_inspect_is_custom(&tag) {
                method = crate::stdlib::nodelib::inspect_hook(&tag)?;
            }
        }
    }
    if with_host(|h| is_callable(h, &method)) {
        if ctx.is_none() {
            *ctx = Some(custom_inspect_args()?);
        }
        let (opts, inspect) = ctx.clone().unwrap_or((Value::Undef, Value::Undef));
        let max = inspect_max_depth();
        let depth = with_host(|h| {
            depth_value(
                h,
                max.saturating_sub(if max >= UNLIMITED_DEPTH { 0 } else { level }),
            )
        });
        let saved = InspectOptions::current();
        let ret = invoke(&method, vec![depth, opts, inspect], Some(v.clone()));
        saved.apply();
        let ret = ret?;
        // Past the depth limit node's own hooks return the instance. One whose
        // state is all private then has no key to cut off and prints as empty; a
        // Blob's state is symbol-keyed.
        if with_host(|h| h.strict_eq(&ret, v)) {
            let name = with_host(|h| h.ctor_name(v));
            let text = match crate::stdlib::native_tag(v).as_deref() {
                Some("URL" | "AbortController" | "TextEncoder") => Some(format!("{name} {{}}")),
                Some("Blob" | "File") => Some(format!("[{name}]")),
                _ => None,
            };
            if let Some(text) = text {
                CUSTOM_RENDERS.with(|m| m.borrow_mut().insert(*id, CustomRender::Text(text)));
                return Ok(());
            }
        }
        if !with_host(|h| h.strict_eq(&ret, v)) {
            let text = with_host(|h| match h.get(&ret) {
                _ if matches!(ret, Value::Str(_)) => Some(h.str_of(&ret)),
                Some(JsObj::Str(s)) => Some(s.clone()),
                _ => None,
            });
            let render = match text {
                Some(s) => CustomRender::Text(s),
                None => {
                    collect_custom_renders(&ret, level, seen, ctx)?;
                    CustomRender::Value(ret)
                }
            };
            CUSTOM_RENDERS.with(|m| m.borrow_mut().insert(*id, render));
            return Ok(());
        }
    }
    // A core-module namespace (`require('path')`) inspects as node prints it:
    // a plain object of its members. Rendering one needs each member's VALUE,
    // which cannot be built under the render's host borrow, so a snapshot is
    // built here and rendered in its place — one per module per render, so
    // `path.posix` inside `path` is the same object and prints `[Circular]`.
    if let Some(ns) = with_host(|h| match h.get(v) {
        Some(JsObj::Builtin(n))
            if !builtin_is_callable(n) && crate::stdlib::core_keys(n).is_some() =>
        {
            Some(n.clone())
        }
        _ => None,
    }) {
        let snap = namespace_snapshot(&ns);
        CUSTOM_RENDERS.with(|m| {
            m.borrow_mut()
                .insert(*id, CustomRender::Value(snap.clone()))
        });
        return collect_custom_renders(&snap, level, seen, ctx);
    }
    // Only a value the render EXPANDS has its children rendered.
    if level > inspect_max_depth() {
        return Ok(());
    }
    let children: Vec<Value> = with_host(|h| match h.get(v) {
        Some(JsObj::Array(items)) => items.clone(),
        Some(JsObj::Map { entries, .. }) => entries
            .values()
            .flat_map(|(k, val)| [k.clone(), val.clone()])
            .collect(),
        Some(JsObj::Set { entries, .. }) => entries.values().cloned().collect(),
        Some(JsObj::Object(props)) => props
            .iter()
            .filter(|(k, _)| {
                (!k.starts_with("@@") || h.symbol_of_key(k).is_some())
                    && h.prop_attrs(v, k).enumerable
            })
            .map(|(_, val)| val.clone())
            .collect(),
        _ => Vec::new(),
    });
    for c in &children {
        collect_custom_renders(c, level + 1, seen, ctx)?;
    }
    // `getters`: read each own enumerable accessor the option selects, as
    // node's `formatProperty` does, so the walk can print what it returned.
    let mode = INSPECT_GETTERS.with(|x| x.get());
    if mode != 0 {
        let getters: Vec<(String, Value)> = with_host(|h| {
            h.own_accessor_keys(v)
                .into_iter()
                .filter(|k| h.prop_attrs(v, k).enumerable)
                .filter_map(|k| match h.own_accessor(v, &k)? {
                    (Some(g), set) if mode == 1 || (mode == 2) == set.is_none() => Some((k, g)),
                    _ => None,
                })
                .collect()
        });
        for (k, g) in getters {
            let read = match invoke(&g, Vec::new(), Some(v.clone())) {
                Ok(val) => {
                    collect_custom_renders(&val, level + 1, seen, ctx)?;
                    Ok(val)
                }
                Err(e) => {
                    let thrown = uncaught_text(&e);
                    Err(with_host(|h| h.new_str(thrown)))
                }
            };
            GETTER_RENDERS.with(|m| m.borrow_mut().insert((*id, k), read));
        }
    }
    Ok(())
}

/// `util.inspect` break length (the width past which entries wrap). Node's default.
fn break_length() -> usize {
    INSPECT_BREAK_LENGTH.with(|x| x.get())
}
/// Node's default `compact` setting (the `compact * 4` column cap term).
/// Node's DEFAULT `compact` setting, and the initial value of
/// `INSPECT_COMPACT`. The grid's column cap is `compact * 4`, so it has to be
/// read through `inspect_compact()` at render time: under `{ compact: 1 }` node
/// lays a byte array out four columns wide, and the hardcoded 3 gave twelve.
const DEFAULT_COMPACT: i64 = 3;
/// Node's default `maxArrayLength` — the initial value of
/// `INSPECT_MAX_ARRAY_LENGTH`, which `util.inspect(v, { maxArrayLength: N })`
/// overrides per call. Read it through `inspect_max_array_length()`, never
/// directly: as a bare constant the option had no effect and a 120-element array
/// was truncated at 100 even under `maxArrayLength: Infinity`.
pub(crate) const DEFAULT_MAX_ARRAY_LENGTH: usize = 100;

/// Whether `output` fits on a single line — a faithful port of Node's
/// `isBelowBreakLength` (no colors, no `base`). `start` is the caller's seed
/// length (braces + indentation + slack).
fn is_below_break_length(output: &[String], start: usize) -> bool {
    let limit = break_length();
    let mut total = output.len() + start;
    if total + output.len() > limit {
        return false;
    }
    for o in output {
        if o.contains('\n') {
            return false;
        }
        total += o.chars().count();
        if total > limit {
            return false;
        }
    }
    true
}

/// Faithful port of Node's `util.inspect` `groupArrayElements`: lay out the
/// already-formatted element strings into an aligned multi-column grid. Returns
/// `(lines, grouped)` — `grouped` is false when Node would leave the output
/// ungrouped (so the caller falls back to single-line / one-per-line).
fn group_array_elements(
    host: &JsHost,
    output: &[String],
    values: &[Value],
    indentation_lvl: usize,
    has_tail: bool,
) -> (Vec<String>, bool) {
    let separator_space = 2usize; // ", " between entries
                                  // A `... N more items` tail is not an element: node drops it from the grid
                                  // (`outputLength--`) so it neither widens a column nor occupies a cell, then
                                  // re-appends it as its own final line.
    let output_length = output.len() - usize::from(has_tail);
    let data_len: Vec<usize> = output.iter().map(|o| o.chars().count()).collect();
    let mut total_length = 0usize;
    let mut max_length = 0usize;
    for &len in &data_len[..output_length] {
        total_length += len + separator_space;
        if len > max_length {
            max_length = len;
        }
    }
    let actual_max = max_length + separator_space;
    // Only group when ≥3 entries fit across AND the entries aren't wildly uneven.
    if !(actual_max * 3 + indentation_lvl < break_length()
        && (total_length as f64 / actual_max as f64 > 5.0 || max_length <= 6))
    {
        return (output.to_vec(), false);
    }
    let approx_char_heights = 2.5f64;
    // Node divides by `output.length` here, NOT `outputLength`: the
    // `... N more items` tail counts toward the average even though it was
    // dropped from the totals, which shifts the column count of a truncated
    // array (`"x".repeat(200).split("")` lays out 12 columns, not 11).
    let average_bias = (actual_max as f64 - total_length as f64 / output.len() as f64).sqrt();
    let biased_max = (actual_max as f64 - 3.0 - average_bias).max(1.0);
    // Ideally a square grid; capped by break length, compact*4, and 15 columns.
    let columns = [
        ((approx_char_heights * biased_max * output_length as f64).sqrt() / biased_max).round()
            as i64,
        ((break_length() - indentation_lvl) as f64 / actual_max as f64).floor() as i64,
        inspect_compact().saturating_mul(4),
        15,
    ]
    .into_iter()
    .min()
    .unwrap();
    if columns <= 1 {
        return (output.to_vec(), false);
    }
    let columns = columns as usize;
    // The widest entry (plus separator) in each column.
    let mut max_line_length = vec![0usize; columns];
    for (i, slot) in max_line_length.iter_mut().enumerate() {
        let mut line_length = 0;
        let mut j = i;
        while j < output_length {
            if data_len[j] > line_length {
                line_length = data_len[j];
            }
            j += columns;
        }
        *slot = line_length + separator_space;
    }
    // Right-align (padStart) only when every element is a number/bigint.
    let pad_start = values.iter().all(|v| {
        matches!(v, Value::Int(_) | Value::Float(_))
            || matches!(host.get(v), Some(JsObj::BigInt(_)))
    });
    let mut tmp = Vec::new();
    let mut i = 0;
    while i < output_length {
        let max = (i + columns).min(output_length);
        let mut str_line = String::new();
        let mut j = i;
        while j < max.saturating_sub(1) {
            // `output[j]` has no colors here, so padding == max_line_length[col].
            let col = j - i;
            let cell = format!("{}, ", output[j]);
            let target = max_line_length[col];
            str_line.push_str(&pad_to(&cell, target, pad_start));
            j += 1;
        }
        // The last cell of the row: right-aligned entries pad without the ", ".
        if pad_start {
            let col = j - i;
            let target = max_line_length[col] - separator_space;
            str_line.push_str(&pad_to(&output[j], target, true));
        } else {
            str_line.push_str(&output[j]);
        }
        tmp.push(str_line);
        i += columns;
    }
    if has_tail {
        tmp.push(output[output_length].clone());
    }
    (tmp, true)
}

/// Pad `s` to `width` chars: right-justified when `pad_start`, else left-justified.
/// (Padding is measured in chars; already ANSI-free here.)
fn pad_to(s: &str, width: usize, pad_start: bool) -> String {
    let len = s.chars().count();
    if len >= width {
        return s.to_string();
    }
    let fill = " ".repeat(width - len);
    if pad_start {
        format!("{fill}{s}")
    } else {
        format!("{s}{fill}")
    }
}

/// Quote a string the way `util.inspect` does — a port of `strEscape` in Node's
/// `lib/internal/util/inspect.js`.
///
/// The quote character is chosen so the contents need as little escaping as
/// possible: single quotes normally, double quotes when the string contains a
/// `'` but no `"`, and a backtick when it contains both (and neither a backtick
/// nor a `${`). Only the ACTIVE quote is backslash-escaped, alongside `\` and
/// the C0 controls + DEL, which use Node's `meta` table (`\n`, `\t`, `\b`,
/// `\f`, `\r` short forms; `\x0B`, `\x1F`, `\x7F` uppercase-hex otherwise).
fn quote_str(s: &str) -> String {
    let quote = if !s.contains('\'') {
        '\''
    } else if !s.contains('"') {
        '"'
    } else if !s.contains('`') && !s.contains("${") {
        '`'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            _ if c == quote => {
                out.push('\\');
                out.push(c);
            }
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\u{0}'..='\u{1f}' | '\u{7f}' => out.push_str(&format!("\\x{:02X}", c as u32)),
            _ => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Render an object key: bare if it is a valid identifier, quoted otherwise.
fn fmt_key(k: &str) -> String {
    // node prints an OWN `__proto__` key computed-style, so it cannot be read
    // back as the prototype setter: `{ ['__proto__']: 5 }`.
    if k == "__proto__" {
        return "['__proto__']".to_string();
    }
    let ok = !k.is_empty()
        && k.chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            .unwrap_or(false)
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if ok {
        k.to_string()
    } else {
        quote_str(k)
    }
}

// ── iteration ────────────────────────────────────────────────────────────────

impl JsHost {
    /// Collect an iterable into a vector of values (arrays, strings, Map/Set).
    /// Generators and user `Symbol.iterator` objects go through `iter_all`, which
    /// holds no host borrow across resumes.
    pub fn iter_vec(&mut self, v: &Value) -> Result<Vec<Value>, String> {
        match self.get(v) {
            Some(JsObj::Array(items)) => Ok(items.clone()),
            Some(JsObj::Str(s)) => {
                let chars: Vec<String> = s.chars().map(|c| c.to_string()).collect();
                Ok(chars.into_iter().map(|c| self.new_str(c)).collect())
            }
            // A live array iterator, read from where its cursor stands. The
            // backing slots only: `iter_all` steps one through `[[Get]]` instead.
            Some(JsObj::Iter {
                idx,
                array: Some((arr, kind)),
                ..
            }) => {
                let (idx, kind) = (*idx, *kind);
                let items = match self.get(arr) {
                    Some(JsObj::Array(items)) if idx < items.len() => items[idx..].to_vec(),
                    _ => Vec::new(),
                };
                Ok(items
                    .into_iter()
                    .enumerate()
                    .map(|(n, v)| {
                        let key = Value::Float((idx + n) as f64);
                        match kind {
                            ArrayIterKind::Keys => key,
                            ArrayIterKind::Values => v,
                            ArrayIterKind::Entries => self.new_array(vec![key, v]),
                        }
                    })
                    .collect())
            }
            Some(JsObj::Iter { items, idx, .. }) => Ok(items[*idx..].to_vec()),
            Some(JsObj::Set { entries, .. }) => Ok(entries.values().cloned().collect()),
            Some(JsObj::Map { entries, .. }) => {
                // Map iterates as `[key, value]` pairs.
                let pairs: Vec<(Value, Value)> = entries.values().cloned().collect();
                Ok(pairs
                    .into_iter()
                    .map(|(k, v)| self.new_array(vec![k, v]))
                    .collect())
            }
            // A `Buffer` iterates over its BYTES and a typed array over its
            // ELEMENTS — both are iterable in Node. Only `@@bytes` was handled
            // here, so `[...buf]` worked while `[...new Uint8Array([1])]` threw
            // "object is not iterable", which is the same invariant holding at
            // one of its two sites.
            Some(JsObj::Object(props))
                if props.contains_key("@@bytes") || props.contains_key("@@buffer") =>
            {
                // Iterating a view over a DETACHED buffer throws, naming the
                // `values` iterator — reading its elements answers zero length,
                // but spreading it is a method call and does not.
                if crate::stdlib::typedarray::view_detached_h(self, v) {
                    return Err(crate::stdlib::typedarray::detached_error(
                        "%TypedArray%.prototype",
                        "values",
                        false,
                    ));
                }
                Ok(crate::stdlib::typedarray::elems_mut_host(self, v))
            }
            // V8 names the VALUE, not its type: `[...5]` is `5 is not iterable`,
            // `[...{}]` is `{} is not iterable`. Reporting `typeof` instead
            // produced `number is not iterable`, which no engine emits.
            _ => {
                let shown = self.inspect(v);
                Err(type_error(&format!("{shown} is not iterable")))
            }
        }
    }

    /// Enumerable string keys of an object/array (for `for-in`). Internal
    /// symbol-keyed props (`@@…`) are not enumerable.
    /// `for-in` visits own enumerable keys, then every *inherited* enumerable key
    /// not already seen, walking the whole prototype chain. Class methods and the
    /// builtin prototypes are non-enumerable, so in practice this only surfaces
    /// keys a script put on a prototype itself (`F.prototype.y = 2`) — but that
    /// is exactly the constructor-function idiom older packages are written in.
    pub fn enum_keys(&mut self, v: &Value) -> Vec<Value> {
        let mut keys = self.own_enum_key_names(v);
        let mut cur = self.proto_of(v);
        let mut hops = 0;
        while let Some(p) = cur {
            // A cyclic or pathologically deep chain must not hang the loop.
            hops += 1;
            if hops > 100 || matches!(p, Value::Undef) || self.is_null(&p) {
                break;
            }
            for k in self.own_enum_key_names(&p) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            cur = self.proto_of(&p);
        }
        keys.into_iter().map(|k| self.new_str(k)).collect()
    }

    /// The own *enumerable* string keys of `v`, in property order — the single
    /// source of truth behind `for-in`, `Object.keys`/`values`/`entries`,
    /// object spread, `Object.assign` and `JSON.stringify`. Internal slots
    /// (`@@…`) and anything marked non-enumerable via
    /// `prop_attrs` are excluded.
    pub fn own_enum_key_names(&self, v: &Value) -> Vec<String> {
        self.own_key_names(v, true)
    }

    /// Own string keys of `v` in insertion order. `enum_only` drops the
    /// non-enumerable ones (`Object.keys`); otherwise every own key is reported
    /// (`getOwnPropertyNames`/`Reflect.ownKeys`).
    pub fn own_key_names(&self, v: &Value, enum_only: bool) -> Vec<String> {
        let mut keys = self.own_enum_data_keys(v, enum_only);
        // A global a SCRIPT created (`x = 1` with no declaration) is an own
        // ENUMERABLE property of the global object, but lives in the globals map
        // rather than in its property map — so no listing saw it, while
        // `globalThis.x` read it back and its descriptor called it enumerable.
        //
        // Node's own enumerable globals (`setTimeout`, `structuredClone`, …) come
        // FIRST, in bootstrap order, and are not in either map. Two kinds of
        // name in the globals map are not properties of the global object at
        // all: the CommonJS wrapper's parameters and the compiler's `.`-prefixed
        // temporaries (`.forin0`), which no identifier can spell.
        if self.is_global_object(v) {
            // The globals map holds every script-created global in CREATION
            // order (`globalThis.y = 1` writes it as well as the property map),
            // so it is walked before the property map's own order.
            let mut listed: Vec<String> = if enum_only {
                crate::builtins::enumerable_lazy_globals()
                    .map(str::to_string)
                    .collect()
            } else {
                crate::builtins::own_lazy_globals()
                    .map(str::to_string)
                    .collect()
            };
            for k in self.globals.keys() {
                if crate::builtins::is_script_global_name(k)
                    && !self.global_lexicals.contains(k)
                    && (!enum_only || self.prop_attrs(v, k).enumerable)
                    && !listed.contains(k)
                {
                    listed.push(k.clone());
                }
            }
            for k in keys.drain(..) {
                if !listed.contains(&k) {
                    listed.push(k);
                }
            }
            keys = listed;
        }
        // A RegExp's `lastIndex` is a SYNTHESIZED own property — it lives in the
        // `RegExpObj` struct, not a property map — so nothing above can list it.
        // Non-enumerable, so only `getOwnPropertyNames` sees it.
        if !enum_only && matches!(self.get(v), Some(JsObj::RegExp(_))) {
            keys.push("lastIndex".to_string());
        }
        // An accessor defined before its object had any ordering marker (a class
        // prototype accessor, say) still has to appear.
        for k in self.own_accessor_keys(v) {
            if (!enum_only || self.prop_attrs(v, &k).enumerable) && !keys.contains(&k) {
                keys.push(k);
            }
        }
        // Only STRING keys belong here. An accessor resolved from its ordering
        // marker or from the accessor table may be symbol-keyed, and listing it
        // leaked the internal spelling: `Object.getOwnPropertyNames` of
        // `{ get [Symbol.split]() {} }` reported `'@@split'`.
        keys.retain(|k| !k.starts_with("@@"));
        // OrdinaryOwnPropertyKeys (10.1.11.1): every array-index key first, in
        // ascending numeric order, then the other string keys in creation
        // order. A function's or class's own keys (`static 2() {}`,
        // `f[0] = 1`) and a class prototype's methods kept creation order. The
        // partition is stable, so a listing that is already ordered (an
        // array's indices, then `length`) comes through unchanged.
        let (mut ordered, rest): (Vec<String>, Vec<String>) =
            keys.into_iter().partition(|k| array_index(k).is_some());
        ordered.sort_by_key(|k| array_index(k));
        ordered.extend(rest);
        ordered
    }

    /// The keys that own a slot in the object's property map, in insertion
    /// order, resolving accessor ordering markers back to their real key.
    /// Every global a SCRIPT created, in creation order — the own enumerable
    /// keys of the global object that live in the globals map rather than in
    /// its property map. `x = 1` with no declaration makes one, and
    /// `Object.keys(globalThis)` reports it in node.
    pub fn script_global_names(&self) -> Vec<String> {
        self.globals.keys().cloned().collect()
    }
    /// Drop a global a script created. Reports whether it was there.
    pub fn remove_global(&mut self, name: &str) -> bool {
        self.globals.shift_remove(name).is_some()
    }
    /// The string keys a property map holds, accessor order markers resolved and
    /// internal slots left out.
    fn stored_key_names<'a>(
        &'a self,
        owner: &'a Value,
        props: &'a IndexMap<String, Value>,
        enum_only: bool,
    ) -> impl Iterator<Item = String> + 'a {
        props
            .keys()
            .filter_map(|k| match k.strip_prefix(ORD_MARKER) {
                Some(real) => Some(real.to_string()),
                None if !k.starts_with("@@") => Some(k.clone()),
                None => None,
            })
            .filter(move |k| !enum_only || self.prop_attrs(owner, k).enumerable)
    }

    fn own_enum_data_keys(&self, v: &Value, enum_only: bool) -> Vec<String> {
        match self.get(v) {
            // A `Buffer` is an index-keyed exotic: its own enumerable keys are
            // `"0".."len-1"` (the bytes live in the hidden `@@bytes` slot), never
            // the `length`/`byteLength` view metadata, which V8 keeps on the
            // prototype chain or as non-enumerable own slots.
            // A `Buffer` and every other typed array are index-keyed exotics:
            // their own enumerable keys are `"0".."len-1"` (the elements live in
            // a hidden slot), never the `length`/`byteLength` view metadata,
            // which V8 keeps on the prototype chain or as non-enumerable own
            // slots. Only `Buffer` had this arm, so `Object.keys(u8)` was empty
            // and `JSON.stringify(u8)` was `{}` where node gives
            // `{"0":10,"1":9}` — `hasOwnProperty(0)` already answered true, so
            // the two views of the same question disagreed.
            Some(JsObj::Object(props))
                if matches!(
                    props.get("@@native").map(|t| self.str_of(t)).as_deref(),
                    Some("Buffer") | Some("TypedArray")
                ) =>
            {
                // A view over a DETACHED buffer has no index properties at all:
                // its own `length` still holds the old count, so reading that
                // back left `Object.keys` listing eight names over no bytes.
                // A Buffer counts its window onto its store; every other view
                // reports the element count of its window onto the ArrayBuffer.
                let n = if crate::stdlib::typedarray::view_detached_h(self, v) {
                    0
                } else if props.contains_key("@@bytes") {
                    crate::stdlib::buffer::window_h(self, props).1
                } else {
                    props
                        .get("length")
                        .map(|l| self.to_number(l))
                        .unwrap_or(0.0) as usize
                };
                // Properties a script added follow the elements.
                let added = self
                    .stored_key_names(v, props, enum_only)
                    .filter(|k| !crate::stdlib::typedarray::VIEW_SLOTS.contains(&k.as_str()));
                (0..n).map(|i| i.to_string()).chain(added).collect()
            }
            Some(JsObj::Object(props)) => self.stored_key_names(v, props, enum_only).collect(),
            // A STRING is an index-keyed exotic too (10.4.3): its own keys are
            // its UTF-16 code-unit indices, plus the non-enumerable `length`.
            // Without this arm every whole-object view of a string primitive was
            // empty — `for (const k in 'ab')` iterated nothing, `Object.keys`
            // and `Object.assign({}, 'ab')` reported `{}` — while `'ab'[0]` and
            // `'ab'.length` answered normally, so the two views disagreed. The
            // spread form `{...'ab'}` went through a different path and was
            // already right, which is what made the gap easy to miss.
            Some(JsObj::Str(s)) => {
                let mut keys: Vec<String> =
                    (0..crate::utf16::len(s)).map(|i| i.to_string()).collect();
                if !enum_only {
                    keys.push("length".into());
                }
                keys
            }
            // `OrdinaryOwnPropertyKeys` on an array exotic: the integer indices
            // ascending, then the exotic non-enumerable `length`, then the
            // ordinary string keys in insertion order. Those ordinary keys have
            // no property map to live in — a `str.match()` result's
            // `index`/`input`/`groups` and any user-assigned `arr.foo` are kept
            // in the fn-prop side table — so they are read back from there.
            Some(JsObj::Array(items)) => {
                // An ELIDED element is not an own property at all, so it
                // contributes no key — the difference behind
                // `Object.keys([1,,3])` being `['0','2']`.
                let mut keys: Vec<String> = (0..items.len())
                    .filter(|i| !self.is_hole(v, *i))
                    .map(|i| i.to_string())
                    .collect();
                if !enum_only {
                    keys.push("length".into());
                }
                keys.extend(self.fn_prop_keys(v).into_iter().filter(|k| {
                    !k.starts_with("@@") && (!enum_only || self.prop_attrs(v, k).enumerable)
                }));
                keys
            }
            // A function/class keeps every own property in the side table. Its
            // exotic `name`/`length`/`prototype` and its class methods are all
            // non-enumerable, so under `enum_only` what is left is exactly what
            // a script assigned; `getOwnPropertyNames` reports the exotics too,
            // in V8's order (`length`, `name`, `prototype`, then the rest).
            Some(JsObj::Func(_)) | Some(JsObj::Class(_)) | Some(JsObj::BoundFunc { .. }) => {
                let mut keys: Vec<String> = Vec::new();
                if !enum_only {
                    if !self.fn_intrinsic_deleted(v, "length") {
                        keys.push("length".into());
                    }
                    if !self.fn_intrinsic_deleted(v, "name") {
                        keys.push("name".into());
                    }
                    if self.owns_prototype(v) {
                        keys.push("prototype".into());
                    }
                }
                let rest: Vec<String> = self
                    .fn_prop_keys(v)
                    .into_iter()
                    // An accessor's ordering marker resolves back to its real
                    // key, so a static getter enumerates where it was declared.
                    .filter_map(|k| match k.strip_prefix(ORD_MARKER) {
                        Some(real) => Some(real.to_string()),
                        None if !k.starts_with("@@") => Some(k),
                        None => None,
                    })
                    .filter(|k| {
                        !keys.contains(k) && (!enum_only || self.prop_attrs(v, k).enumerable)
                    })
                    .collect();
                keys.extend(rest);
                keys
            }
            // A builtin namespace (`require('buffer')`, `Buffer`) enumerates the
            // members node-js implements, so a package that copies a namespace
            // key-by-key gets the working set instead of an empty object.
            Some(JsObj::Builtin(ns))
                if enum_only && !crate::stdlib::namespace_statics_enumerable(ns) =>
            {
                Vec::new()
            }
            Some(JsObj::Builtin(ns)) => crate::stdlib::namespace_keys(&ns.clone()),
            // A `Map`/`Set`/`Promise`/`RegExp`/generator holds only its internal
            // slots, so what a script assigned lives in the side table — and is
            // just as much an own property as an object's.
            Some(_) => self
                .fn_prop_keys(v)
                .into_iter()
                .filter(|k| {
                    !k.starts_with("@@") && (!enum_only || self.prop_attrs(v, k).enumerable)
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The own enumerable `(key, value)` pairs of `v`. Buffer index keys resolve
    /// through the byte store; everything else reads the property map. Own
    /// accessor keys come back as `Undef` here — `own_enum_entries_deep` runs
    /// their getters, which cannot happen under the host borrow.
    pub fn own_enum_entries(&self, v: &Value) -> Vec<(String, Value)> {
        self.own_enum_key_names(v)
            .into_iter()
            .map(|k| {
                let val = match self.get(v) {
                    // A Buffer's index keys read out of the hidden `@@bytes`
                    // array; resolve inline rather than through
                    // `buffer::byte_get`, which would re-borrow the host.
                    Some(JsObj::Object(props)) => props.get(&k).cloned().unwrap_or_else(|| {
                        // A Buffer's elements live in `@@bytes` and every
                        // other typed array's in `@@elems`; both are index
                        // keys with no entry in the property map.
                        match k.parse::<usize>() {
                            Ok(i) => crate::stdlib::typedarray::elems_with_host(self, v)
                                .get(i)
                                .cloned()
                                .unwrap_or(Value::Undef),
                            _ => Value::Undef,
                        }
                    }),
                    // A Map/Set/Promise/RegExp/generator keeps every own
                    // property in the side table.
                    Some(
                        JsObj::Map { .. }
                        | JsObj::Set { .. }
                        | JsObj::Promise { .. }
                        | JsObj::RegExp(_)
                        | JsObj::Generator { .. }
                        | JsObj::Symbol { .. }
                        | JsObj::BigInt(_)
                        | JsObj::Iter { .. },
                    ) => self.fn_prop(v, &k).unwrap_or(Value::Undef),
                    // An index reads the element; any other own key (`foo`,
                    // a match result's `index`) lives in the side table.
                    Some(JsObj::Array(items)) => k
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| items.get(i).cloned())
                        .or_else(|| self.fn_prop(v, &k))
                        .unwrap_or(Value::Undef),
                    Some(JsObj::Func(_)) | Some(JsObj::Class(_)) => {
                        self.fn_prop(v, &k).unwrap_or(Value::Undef)
                    }
                    _ => Value::Undef,
                };
                (k, val)
            })
            .collect()
    }
}

/// The own enumerable `(key, value)` pairs of `v` with every enumerable own
/// accessor's getter invoked — the observable shape `Object.values`,
/// `Object.entries`, object spread and `JSON.stringify` all need. Must be called
/// outside a `with_host` borrow because a getter re-enters the host.
pub fn own_enum_entries_deep(v: &Value) -> Result<Vec<(String, Value)>, String> {
    // A Proxy has no property map at all: its own enumerable entries come from
    // the `ownKeys` + `getOwnPropertyDescriptor` + `get` traps. A trap that
    // throws surfaces as an empty result here because this signature is
    // infallible; the callers that MUST propagate a trap throw (`Object.keys`
    // and friends) go through `builtins::object_keys`, which does.
    if with_host(|h| h.kind_of(v)) == Some(ObjKind::Proxy) {
        return crate::proxy::own_enum_entries(v);
    }
    // A builtin namespace (`require('path')`, `Buffer`) has no property map at
    // all: its members are resolved on demand by `namespace_property`, which
    // re-enters the host and so cannot run inside `own_enum_entries`'s borrow.
    // Without this, spread and `Object.assign` copied the namespace's KEYS with
    // `undefined` for every value — measured against node v26.7.0,
    // `{...require('path')}.join` was `undefined` here and a function there,
    // while `Object.entries(require('path'))` (which resolves through
    // `builtins`, not through this borrow) was already correct. Two enumeration
    // paths, one of them silently value-less.
    if let Some(ns) = with_host(|h| match h.get(v) {
        Some(JsObj::Builtin(ns)) => Some(ns.clone()),
        _ => None,
    }) {
        return Ok(with_host(|h| h.own_enum_key_names(v))
            .into_iter()
            .map(|k| {
                let val = crate::builtins::namespace_property(&ns, &k);
                (k, val)
            })
            .collect());
    }
    // A string primitive's own entries are its code units. `own_enum_entries`
    // cannot build them: allocating the one-character string for each index
    // needs `&mut` host access, and it runs under a shared borrow.
    if let Some(sv) = with_host(|h| match h.get(v) {
        Some(JsObj::Str(s)) => Some(s.clone()),
        _ => None,
    }) {
        let units = crate::utf16::Units::of(&sv);
        return Ok(with_host(|h| {
            (0..units.len())
                .filter_map(|i| units.unit_str(i).map(|c| (i.to_string(), h.new_str(c))))
                .collect()
        }));
    }
    // The global object's enumerable builtins and script-created globals live
    // outside its property map, so each value is a full property READ —
    // `Object.entries(globalThis)` paired every key with `undefined`.
    if with_host(|h| h.is_global_object(v)) {
        let keys = with_host(|h| h.own_enum_key_names(v));
        let mut out = Vec::with_capacity(keys.len());
        for k in keys {
            let val = crate::builtins::get_property(v, &k)?;
            out.push((k, val));
        }
        return Ok(out);
    }
    let accessor_keys: Vec<String> = with_host(|h| {
        h.own_accessor_keys(v)
            .into_iter()
            .filter(|k| h.prop_attrs(v, k).enumerable)
            .collect()
    });
    let entries = with_host(|h| h.own_enum_entries(v));
    // A getter that THROWS propagates: `Object.entries`, `Object.assign`,
    // object spread and `JSON.stringify` all read through here, and every one
    // of them swallowed the exception and reported the property as absent (or
    // as `null`) instead.
    let mut out = Vec::with_capacity(entries.len());
    for (k, val) in entries {
        if accessor_keys.contains(&k) {
            out.push((k.clone(), get_prop_chain(v, &k)?));
        } else {
            out.push((k, val));
        }
    }
    Ok(out)
}

// ── function invocation ──────────────────────────────────────────────────────

/// Marshal a JS call argument into a native fusevm `Value` for `rust { }` FFI.
/// JS strings ride as `Value::Obj(JsObj::Str)` heap handles, which fusevm's
/// marshaller cannot read (it calls `Value::to_str`, which returns `"(obj:N)"`
/// for a handle); rewrite them to a native `Value::Str`. Numbers are already
/// native `Value::Int`/`Value::Float`, so they pass through (fusevm coerces
/// Float→i64/f64 per the export signature).
fn marshal_ffi_arg(v: &Value) -> Value {
    match v {
        Value::Obj(_) => match with_host(|h| h.as_str(v)) {
            Some(s) => Value::str(s),
            None => v.clone(),
        },
        _ => v.clone(),
    }
}

/// Resolve a bare name and call it (`f(args)`, `parseInt(args)`).
pub fn call_named(name: &str, args: Vec<Value>) -> Result<Value, String> {
    // Inline Rust FFI: the `rust { ... }` desugar emits `__rust_compile(b64,
    // line)`; compile + register the block's exported functions, returning JS
    // `undefined` (`Value::Undef`).
    if name == "__rust_compile" {
        let b64 = args
            .first()
            .map(|v| with_host(|h| h.str_of(v)))
            .unwrap_or_default();
        return fusevm::ffi::compile_and_register(&b64).map(|_| Value::Undef);
    }
    if let Some(v) = with_host(|h| h.read_name(name)) {
        return invoke(&v, args, None);
    }
    // A DIRECT eval — the literal `eval(src)` call form — is the ONLY one that
    // evaluates in the CALLER's scope; `(0, eval)(src)`, `const e = eval; e(src)`
    // and `[eval][0](src)` all reach the same function value but are INDIRECT
    // evals and evaluate in the global scope (ECMA-262 19.2.1.1 `PerformEval`).
    // This is the one place the two forms are distinguishable without a compiler
    // change: `call_named` is reached only from `ops::CALL`, which the compiler
    // emits exclusively for a bare-identifier callee, while every value-call form
    // goes through `invoke` → `call_builtin_function`. The `read_name` miss above
    // has already established that `eval` is not shadowed by a user binding.
    if name == "eval" {
        return crate::builtins::eval_source(args.first(), true);
    }
    if crate::builtins::is_known_builtin(name) {
        return crate::builtins::call_builtin_function(name, args);
    }
    // A `rust { ... }` block's exported functions are callable by bareword.
    // Reached only after user names/globals and builtins all miss, so JS code
    // always wins; the registry membership check keeps this off the hot path.
    if fusevm::ffi::is_registered(name) {
        let margs: Vec<Value> = args.iter().map(marshal_ffi_arg).collect();
        if let Some(r) = fusevm::ffi::try_call(name, &margs) {
            return r;
        }
    }
    // A lazily bound global that is not itself a builtin key (`SubtleCrypto`
    // reads as the class kept under another key): call what the READ gives,
    // so `SubtleCrypto()` and `const S = SubtleCrypto; S()` agree.
    if let Some(v) = crate::builtins::global_binding(name) {
        return invoke(&v, args, None);
    }
    Err(ref_error(name))
}

thread_local! {
    /// The constructor a builtin STATIC is currently being invoked on.
    ///
    /// `A.from(x)` on `class A extends Array` re-dispatches against the `Array`
    /// builtin, which is reached by NAME and so cannot see `A`. The species
    /// rules need it: `Array.from`, `Array.of` and every `Promise` static build
    /// their result with `this`, so on a subclass they must construct through
    /// it. A stack, since one static can call another.
    static STATIC_THIS: std::cell::RefCell<Vec<Value>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The receiver check every `Promise` static runs before anything else: a
/// non-object is refused with V8's per-method wording, an object that is not a
/// constructor with `<value> is not a constructor`.
fn promise_static_receiver(name: &str, recv: &Value) -> Result<(), String> {
    let is_object = with_host(|h| !is_primitive(h, recv) && !h.is_nullish(recv));
    if !is_object {
        let msg = match name {
            "Promise.resolve" => "PromiseResolve called on non-object".to_string(),
            "Promise.reject" => "PromiseReject called on non-object".to_string(),
            _ => format!("{name} called on non-object"),
        };
        return Err(type_error(&msg));
    }
    if !with_host(|h| is_callable(h, recv)) {
        let shown = crate::builtins::no_side_effects_string_pub(recv);
        return Err(type_error(&format!("{shown} is not a constructor")));
    }
    Ok(())
}

/// Run `f` with `recv` recorded as the receiver of a builtin static call.
pub fn with_static_this<R>(recv: &Value, f: impl FnOnce() -> R) -> R {
    STATIC_THIS.with(|s| s.borrow_mut().push(recv.clone()));
    let out = f();
    STATIC_THIS.with(|s| {
        s.borrow_mut().pop();
    });
    out
}

/// The constructor the running builtin static was called on, if it was reached
/// through a subclass rather than directly.
pub fn current_static_this() -> Option<Value> {
    STATIC_THIS.with(|s| s.borrow().last().cloned())
}

/// The call half of `proxy.m(...)` once `Get(proxy, "m")` has produced the
/// callable `f`: the method runs with the PROXY as `this`. Split out so a caller
/// that has already done the `Get` (ToPrimitive's `OrdinaryToPrimitive`) does not
/// read the property a second time through the `get` trap.
pub fn call_proxy_method(
    recv: &Value,
    name: &str,
    f: Value,
    args: Vec<Value>,
) -> Result<Value, String> {
    // `Function.prototype.call`/`apply`/`bind`/`toString` and the REFLECTIVE
    // `Object.prototype` methods are generic over `this`. node-js models each
    // as a thunk BOUND to the object it was read off — through a proxy, that
    // is the target — so invoking the thunk answers for the target and skips
    // the traps entirely: `pf.call(1, 2)` never reached the `apply` trap and
    // `p.hasOwnProperty(k)` never reached the descriptor trap. Re-dispatch
    // those against the PROXY, which is the `this` the real method receives.
    //
    // `toString`/`valueOf`/`toLocaleString` are deliberately NOT re-dispatched
    // for a non-callable proxy: they resolve by the TARGET's kind (a proxy of
    // an array stringifies `1,2` through `Array.prototype.toString`, not
    // `[object Object]`), which the bound thunk already gets right.
    if with_host(|h| matches!(h.get(&f), Some(JsObj::BoundMethod { .. }))) {
        if with_host(|h| is_callable(h, recv)) {
            if let Some(r) = crate::builtins::function_builtin_method(recv, name, &args)? {
                return Ok(r);
            }
        }
        if matches!(
            name,
            "hasOwnProperty" | "propertyIsEnumerable" | "isPrototypeOf"
        ) {
            return crate::builtins::object_builtin_method(recv, name, args);
        }
        // The three above resolve by the TARGET's kind, and the thunk is
        // already bound to the target — so it must be invoked WITHOUT a
        // receiver override. Passing the proxy as `this` made the
        // `BoundMethod` arm of `invoke` prefer it over its own receiver and
        // call straight back into this branch, so `String(new Proxy({}, {}))`
        // recursed until the stack overflowed and the process aborted.
        if matches!(name, "toString" | "valueOf" | "toLocaleString") {
            return invoke(&f, args, None);
        }
    }
    invoke(&f, args, Some(recv.clone()))
}

/// `recv.name(args)`.
pub fn call_method(recv: &Value, name: &str, args: Vec<Value>) -> Result<Value, String> {
    // `undefined.foo()` is a `[[Get]]` and THEN a call (13.3.6 EvaluateCall), so
    // the failure is the property read, not the call: node reports
    // `Cannot read properties of undefined (reading 'foo')`. node-js ran the
    // whole method dispatch against the nullish receiver, found nothing, and
    // reported `undefined.foo is not a function` — the wrong error class of
    // message for the single most common runtime fault in JS, and one that
    // points at the callee instead of at the base that was nullish.
    if with_host(|h| h.is_nullish(recv)) {
        return Err(type_error(&format!(
            "Cannot read properties of {} (reading '{name}')",
            with_host(|h| h.str_of(recv))
        )));
    }
    // `proxy.m(…)` is 13.3.6 `EvaluateCall`: `Get(proxy, "m")` — through the
    // `get` trap — then a call with the PROXY as `this`. The `lookup_*` shortcuts
    // below all read a property map a proxy does not have.
    if with_host(|h| h.kind_of(recv)) == Some(ObjKind::Proxy) {
        let f = crate::builtins::get_property(recv, name)?;
        if !with_host(|h| is_callable(h, &f)) {
            return Err(type_error(&format!("{name} is not a function")));
        }
        return call_proxy_method(recv, name, f, args);
    }
    // Namespace builtins (`console`, `Math`, `JSON`, ...): dispatch by qualified
    // name.
    if let Some(ns) = with_host(|h| match h.get(recv) {
        Some(JsObj::Builtin(ns)) => Some(ns.clone()),
        _ => None,
    }) {
        // `stream/web`'s members are the `webstreams.js` port's functions, not
        // dispatch entries: call what the read gives.
        if ns == "stream/web" && crate::stdlib::stream_web::is_class(name) {
            let member = crate::stdlib::stream_web::constant(name).unwrap_or(Value::Undef);
            return invoke(&member, args, Some(recv.clone()));
        }
        let qualified = format!("{ns}.{name}");
        if crate::builtins::is_known_builtin(&qualified) {
            return crate::builtins::call_builtin_function(&qualified, args);
        }
        // A member that is not itself a dispatch entry but reads back as a
        // function — `Function.prototype`, the one callable prototype — is
        // called as what it reads as, with the namespace as `this`.
        let member = crate::builtins::namespace_property(&ns, name);
        if with_host(|h| is_callable(h, &member)) {
            return invoke(&member, args, Some(recv.clone()));
        }
    }
    // Object / instance: an accessor getter that yields a function, an own or
    // inherited method (class methods live on the prototype chain), then an
    // Object.prototype builtin (hasOwnProperty …). Resolve via `lookup_*`
    // directly — NOT get_property — so the Object.prototype-builtin fallback
    // never routes back through a BoundMethod and recurses.
    if with_host(|h| h.kind_of(recv)) == Some(ObjKind::Object) {
        // A native stdlib instance (`Buffer`/crypto `Hash`/`EventEmitter`/`URL`/
        // fs `Stats`/http `ServerResponse`…) carries a hidden `@@native` tag.
        // A user-added or reparented-prototype method takes precedence over the
        // native dispatcher — matching JS resolution order (own → prototype
        // chain). This is what lets Express work: it does
        // `Object.setPrototypeOf(res, app.response)` and calls `res.send(...)`,
        // where `send` is a plain function on the reparented prototype. Native
        // instance methods (`res.end`/`write`/…) are NOT stored as plain
        // function properties, so `lookup_chain` misses them and we fall through
        // to `instance_call` for the real native behavior.
        if let Some(tag) = crate::stdlib::native_tag(recv) {
            if let Some(f) = with_host(|h| lookup_chain(h, recv, name)) {
                if with_host(|h| is_callable(h, &f)) {
                    return invoke(&f, args, Some(recv.clone()));
                }
            }
            // A getter on the chain yielding the method (`stream`'s lazily
            // loaded `Readable.prototype.map`), as for a plain object below.
            if let Some((Some(getter), _)) = with_host(|h| lookup_accessor(h, recv, name)) {
                let f = invoke(&getter, Vec::new(), Some(recv.clone()))?;
                if with_host(|h| is_callable(h, &f)) {
                    return invoke(&f, args, Some(recv.clone()));
                }
            }
            // `Object.prototype` methods reach a native instance too — a Buffer
            // inherits `hasOwnProperty`/`isPrototypeOf` through its prototype
            // chain, and the native dispatcher has no entry for them.
            if crate::builtins::is_object_builtin_method(name)
                && !crate::stdlib::instance_has_method(&tag, name)
            {
                return crate::builtins::object_builtin_method(recv, name, args);
            }
            return crate::stdlib::instance_call(&tag, recv, name, args);
        }
        // A primitive wrapper forwards to the primitive's method table, the
        // same way a native instance forwards to its tag's. A user method on
        // the wrapper or anywhere on its chain still wins first.
        if let Some(prim) = crate::builtins::wrapped_primitive(recv) {
            if let Some(f) = with_host(|h| lookup_chain(h, recv, name)) {
                if with_host(|h| is_callable(h, &f)) {
                    return invoke(&f, args, Some(recv.clone()));
                }
            }
            // The reflective `Object.prototype` methods answer for the WRAPPER
            // — `w.hasOwnProperty("0")` asks about the wrapper's own index
            // properties, not about the string.
            if crate::builtins::is_object_builtin_method(name) {
                return crate::builtins::object_builtin_method(recv, name, args);
            }
            return call_method(&prim, name, args);
        }
        if let Some((Some(getter), _)) = with_host(|h| lookup_accessor(h, recv, name)) {
            let f = invoke(&getter, Vec::new(), Some(recv.clone()))?;
            if with_host(|h| is_callable(h, &f)) {
                return invoke(&f, args, Some(recv.clone()));
            }
        }
        // A Proxy in the prototype chain serves the method through its `get`
        // trap. `lookup_chain` below reads property maps, which a proxy has none
        // of, so without this `child.m()` on `Object.create(proxy)` reported
        // "m is not a function" even though `child.m` already read correctly.
        if crate::builtins::proxy_proto_link(recv, name).is_some() {
            let f = crate::builtins::get_property(recv, name)?;
            if !with_host(|h| is_callable(h, &f)) {
                return Err(type_error(&format!("{name} is not a function")));
            }
            return invoke(&f, args, Some(recv.clone()));
        }
        if let Some(f) = with_host(|h| lookup_chain(h, recv, name)) {
            if with_host(|h| is_callable(h, &f)) {
                return invoke(&f, args, Some(recv.clone()));
            }
            return Err(type_error(&format!("{name} is not a function")));
        }
        // A method patched onto `Object.prototype`. `lookup_chain` cannot find
        // it: a plain object is not LINKED to the intrinsic prototype object,
        // its `Object.prototype` members are synthesized instead. So
        // `Object.prototype.tap = f; ({}).tap()` reported "is not a function"
        // while `({}).tap` already read back as `f`.
        if let Some(f) = crate::builtins::inherited_builtin_static(recv, name) {
            if with_host(|h| is_callable(h, &f)) {
                return invoke(&f, args, Some(recv.clone()));
            }
        }
        // A method from an intrinsic prototype this object's CHAIN passes
        // through — `Object.create(Array.prototype).push(1)`. The read already
        // resolves it through the same owner oracle; dispatch reported "is not
        // a function", the read and the call disagreeing once more.
        if let Some(owner) = crate::builtins::inherited_method_owner_pub(recv, name) {
            if owner != "Object" {
                return crate::builtins::proto_method(recv, &format!("{owner}:{name}"), args);
            }
        }
        if crate::builtins::is_object_builtin_method(name) {
            return crate::builtins::object_builtin_method(recv, name, args);
        }
        if name == "constructor" {
            if let Some(r) = call_default_ctor(recv, &args) {
                return r;
            }
        }
        // The global object serves every builtin global as a property
        // (`globalThis.parseInt`, `globalThis["Map"]`) through the property
        // read, not through the chain walk above; `[[Get]]` then call is the
        // definition of a method call, so use it before giving up.
        if with_host(|h| h.is_global_object(recv)) {
            let f = crate::builtins::get_property(recv, name)?;
            if with_host(|h| is_callable(h, &f)) {
                return invoke(&f, args, Some(recv.clone()));
            }
        }
        return Err(type_error(&format!("{name} is not a function")));
    }
    // Function value methods: call / apply / bind, then any static method stored
    // on the function object.
    if matches!(
        with_host(|h| h.kind_of(recv)),
        Some(ObjKind::Func)
            | Some(ObjKind::Class)
            | Some(ObjKind::BoundFunc)
            | Some(ObjKind::BoundMethod)
            | Some(ObjKind::Builtin)
    ) {
        // A static method (own or inherited): `this` is the constructor (`recv`).
        // It is looked up BEFORE `Function.prototype`'s `call`/`apply`/`bind`/
        // `toString`, since an own property shadows an inherited one — `static
        // call(o) {}` is the class's, not `Function.prototype.call`.
        let stat = if with_host(|h| h.kind_of(recv)) == Some(ObjKind::Class) {
            with_host(|h| h.class_static(recv, name))
        } else {
            with_host(|h| h.fn_prop(recv, name))
        };
        if let Some(f) = stat {
            if with_host(|h| is_callable(h, &f)) {
                return invoke(&f, args, Some(recv.clone()));
            }
        }
        if let Some(r) = crate::builtins::function_builtin_method(recv, name, &args)? {
            return Ok(r);
        }
        // `class_static` only walks user-class `extends` links, so a chain that
        // bottoms out in a BUILTIN constructor (`class D extends Array {}`)
        // could not reach that builtin's statics: `D.from([1,2])` threw
        // "from is not a function" even though `typeof D.from` said `function`.
        // Re-dispatch the call against that ancestor, which is what reaches a
        // builtin namespace's methods.
        if with_host(|h| h.kind_of(recv)) == Some(ObjKind::Class) {
            if let Some(anc) = with_host(|h| h.class_builtin_ancestor(recv)) {
                if with_host(|h| h.kind_of(&anc)) == Some(ObjKind::Builtin) {
                    // The subclass is recorded so a species-aware static
                    // (`Array.from`, `Promise.resolve`, …) builds its result
                    // through it rather than through the builtin.
                    return with_static_this(recv, || call_method(&anc, name, args));
                }
            }
        }
        // A method inherited via the function's [[Prototype]] chain (set with
        // `Object.setPrototypeOf(fn, proto)`) — the `router` package's router
        // functions inherit `route`/`use`/`get`/… from `Router.prototype`.
        if let Some(f) = with_host(|h| lookup_chain(h, recv, name)) {
            if with_host(|h| is_callable(h, &f)) {
                return invoke(&f, args, Some(recv.clone()));
            }
        }
        // An `Object.prototype` method invoked with a builtin namespace/prototype
        // as `this` (`hasOwnProperty.call(Map.prototype, 'get')`, the get-intrinsic
        // ownership probe) — dispatch it against the builtin receiver.
        if with_host(|h| h.kind_of(recv)) == Some(ObjKind::Builtin)
            && crate::builtins::is_object_builtin_method(name)
        {
            return crate::builtins::object_builtin_method(recv, name, args);
        }
    }
    if name == "constructor" {
        if let Some(r) = call_default_ctor(recv, &args) {
            return r;
        }
    }
    // Type methods (array/string/number, Map/Set/Symbol/generator methods).
    crate::builtins::call_type_method(recv, name, args)
}

/// `x.constructor(...)` invoked as a CALL when nothing on `x`'s prototype chain
/// owns a `constructor` slot.
///
/// Reading the property already resolves a builtin instance's native constructor
/// (the `constructor` arm of `builtins::get_property`), but the CALL path only
/// consulted the prototype chain, so the two disagreed:
/// `(function(){}).constructor === Function` read `true` while
/// `(function(){}).constructor('return 9')` threw
/// `TypeError: constructor is not a function`. That call form is exactly how
/// `get-intrinsic` — a transitive dependency of express — reaches the `Function`
/// constructor. Resolved here through the same one definition the read uses, so
/// the two can no longer drift apart. `None` means "not resolvable/callable",
/// leaving the caller's original error in place.
fn call_default_ctor(recv: &Value, args: &[Value]) -> Option<Result<Value, String>> {
    let ctor = crate::builtins::get_property(recv, "constructor").ok()?;
    with_host(|h| is_callable(h, &ctor)).then(|| invoke(&ctor, args.to_vec(), None))
}

/// Call any callable value.
pub fn invoke(callable: &Value, args: Vec<Value>, this: Option<Value>) -> Result<Value, String> {
    // `[[Call]]` on a Proxy runs the `apply` trap (or forwards to the target).
    // Probed by kind first so the ordinary call path never clones its arguments.
    if with_host(|h| h.kind_of(callable)) == Some(ObjKind::Proxy) {
        // 10.5.12: a proxy has `[[Call]]` only when its target does, and that is
        // settled before the handler is consulted — revoked or not.
        if !with_host(|h| is_callable(h, callable)) {
            return Err(type_error(&format!(
                "{} is not a function",
                with_host(|h| h.str_of(callable))
            )));
        }
        return crate::proxy::apply(callable, args, this).map(|r| r.expect("kind_of said Proxy"));
    }
    let obj = with_host(|h| h.get(callable).cloned());
    match obj {
        // A builtin-prototype method thunk (`Object.prototype.toString`): dispatch
        // against the invoke-time `this` (supplied by `.call`/`.apply`).
        Some(JsObj::Builtin(name)) if name.starts_with("@proto:") => {
            let recv = this.unwrap_or(Value::Undef);
            crate::builtins::proto_method(&recv, &name["@proto:".len()..], args)
        }
        // An intrinsic prototype's GETTER, borrowed off its descriptor — the
        // form a library uses to read a slot from an arbitrary receiver
        // (`Object.getOwnPropertyDescriptor(Map.prototype, 'size').get
        // .call(m)`). It brand-checks `this` and reads, or throws naming
        // itself.
        // The setter half of the `arguments`/`caller` poison pill — the only
        // intrinsic accessor here that has one, and it throws like its getter.
        Some(JsObj::Builtin(name)) if name.starts_with("@protoset:") => {
            let _ = &name;
            let recv = this.unwrap_or(Value::Undef);
            // The setter half accepts silently for the same receivers the
            // getter answers for, and throws for the rest.
            if with_host(|h| h.fn_is_sloppy(&recv)) {
                Ok(Value::Undef)
            } else {
                Err(type_error(crate::builtins::POISON_PILL))
            }
        }
        Some(JsObj::Builtin(name)) if name.starts_with("@protoget:") => {
            let recv = this.unwrap_or(Value::Undef);
            let rest = &name["@protoget:".len()..];
            let (ctor, key) = rest.split_once(':').unwrap_or((rest, ""));
            crate::builtins::proto_getter_call(ctor, key, &recv)
        }
        // `NativeCtor.call(obj, …)` — ES5 "constructor stealing", still shipped by
        // libraries that predate `class`. `iconv-lite`'s internal codec is exactly
        // this:
        //
        //     function InternalDecoder(options, codec) { StringDecoder.call(this, codec.enc); }
        //     InternalDecoder.prototype = StringDecoder.prototype;
        //
        // A native constructor builds a fresh tagged object, so initializing the
        // SUPPLIED object means building one and moving its slots across.
        //
        // The guard is deliberately narrow: `obj` must already inherit from THIS
        // constructor's prototype, i.e. the subclass really did adopt it. Without
        // that, `Date.call(x)` and `Buffer.call(x)` — which in JS ignore `this` and
        // return a string / a buffer — would start mutating `x` instead.
        Some(JsObj::Builtin(ref name)) if steals_ctor(name, this.as_ref()) => {
            let target = this.expect("guard checked");
            let built = crate::stdlib::construct(name, &args)
                .expect("guard checked a native constructor")?;
            adopt_native_slots(&target, &built);
            Ok(Value::Undef)
        }
        // `EventEmitter.call(obj)` initializes ANY object: node runs
        // `EventEmitter.init.call(this)`, which leaves existing listeners alone.
        Some(JsObj::Builtin(ref name))
            if name == "EventEmitter"
                && this
                    .as_ref()
                    .is_some_and(|t| with_host(|h| h.kind_of(t)) == Some(ObjKind::Object)) =>
        {
            crate::stdlib::events::init_emitter(this.expect("guard checked"));
            Ok(Value::Undef)
        }
        // A `Promise` static reached through `.call`/`.apply` checks its
        // receiver first, as 27.2.4 does: `Promise.resolve.call(1)` throws.
        Some(JsObj::Builtin(name)) if name.starts_with("Promise.") && this.is_some() => {
            let recv = this.expect("guard checked");
            promise_static_receiver(&name, &recv)?;
            crate::builtins::call_builtin_function(&name, args)
        }
        Some(JsObj::Builtin(name)) => crate::builtins::call_builtin_function(&name, args),
        Some(JsObj::Func(fv)) => run_user_func_of(&fv, args, this, Some(callable.clone())),
        // A method read off an object is modelled as a thunk BOUND to it, but an
        // explicit `.call`/`.apply` receiver still wins — `Function.prototype.call`
        // rebinds `this`, and every `Array.prototype` method is generic over it, so
        // `[].slice.call(arrayLike)` must run against the ARGUMENT. Dropping the
        // override made that read back as the empty array the thunk was read off.
        // A nullish override is ignored: it carries no receiver to dispatch on.
        Some(JsObj::BoundMethod { recv, name }) => {
            let target = match &this {
                Some(t) if !matches!(t, Value::Undef) && !with_host(|h| h.is_null(t)) => t,
                _ => &recv,
            };
            // A thunk read off an ARRAY carries an `Array.prototype` method, and
            // those are generic over `this` — route the rebound call through
            // `proto_method` so an array-LIKE receiver takes the generic path
            // instead of being told the method does not exist.
            if with_host(|h| h.kind_of(&recv)) == Some(ObjKind::Array) {
                return crate::builtins::proto_method(target, &format!("Array:{name}"), args);
            }
            call_method(target, &name, args)
        }
        Some(JsObj::BoundFunc {
            target,
            this: bthis,
            args: pre,
        }) => {
            let mut all = pre;
            all.extend(args);
            invoke(&target, all, Some(bthis))
        }
        Some(JsObj::Class(c)) => Err(type_error(&format!(
            "Class constructor {} cannot be invoked without 'new'",
            c.name
        ))),
        _ => Err(type_error(&format!(
            "{} is not a function",
            with_host(|h| h.str_of(callable))
        ))),
    }
}

/// Whether calling the native constructor `name` with `this` is the ES5
/// constructor-stealing pattern rather than an ordinary call.
///
/// True only when `name` really is a native stdlib constructor AND `this` is a
/// plain object that already inherits from that constructor's prototype — the
/// signature of `Sub.prototype = Native.prototype; Native.call(this, …)`. An
/// object that merely happens to be passed as `this` does not qualify, so
/// `Date.call(x)` / `Buffer.call(x)` keep their JS meaning (ignore `this`).
fn steals_ctor(name: &str, this: Option<&Value>) -> bool {
    let Some(target) = this else { return false };
    if !with_host(|h| matches!(h.get(target), Some(JsObj::Object(_)))) {
        return false;
    }
    // Already initialized (e.g. a re-entrant call) — nothing to steal.
    if crate::stdlib::native_tag(target).is_some() {
        return false;
    }
    let Some(proto) = with_host(|h| h.ensure_ctor_proto(name)) else {
        return false;
    };
    let mut cur = with_host(|h| h.proto_of(target));
    while let Some(p) = cur {
        if p == proto {
            return true;
        }
        cur = with_host(|h| h.proto_of(&p));
    }
    false
}

/// Move a freshly-constructed native instance's state onto `target`, so an
/// object built by a subclass constructor becomes a working instance of the
/// native class. Copies every own key the native constructor set — the hidden
/// `@@`-prefixed slots that carry the state AND the plain ones it exposes
/// (`StringDecoder`'s `encoding`) — without disturbing keys `target` already has.
fn adopt_native_slots(target: &Value, built: &Value) {
    let slots: Vec<(String, Value)> = with_host(|h| match h.get(built) {
        Some(JsObj::Object(p)) => p.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => Vec::new(),
    });
    with_host(|h| {
        if let Some(JsObj::Object(p)) = h.get_mut(target) {
            for (k, v) in slots {
                p.insert(k, v);
            }
        }
    });
}

/// Execute a user function/closure body on a fresh frame.
pub fn run_user_func(fv: &FuncVal, args: Vec<Value>, this: Option<Value>) -> Result<Value, String> {
    run_user_func_of(fv, args, this, None)
}

/// [`run_user_func`] with the function VALUE the call came through, which the
/// `arguments` object needs for its `callee`.
pub fn run_user_func_of(
    fv: &FuncVal,
    args: Vec<Value>,
    this: Option<Value>,
    callee: Option<Value>,
) -> Result<Value, String> {
    run_user_func_full(fv, args, this, None, callee)
}

/// As `run_user_func`, but with an explicit `new.target` (set by `new`).
pub fn run_user_func_nt(
    fv: &FuncVal,
    args: Vec<Value>,
    this: Option<Value>,
    new_target: Option<Value>,
) -> Result<Value, String> {
    run_user_func_full(fv, args, this, new_target, None)
}

fn run_user_func_full(
    fv: &FuncVal,
    args: Vec<Value>,
    this: Option<Value>,
    new_target: Option<Value>,
    callee: Option<Value>,
) -> Result<Value, String> {
    // Consumed first, before anything here can start another call.
    let derived_ctor = with_host(|h| std::mem::take(&mut h.derived_ctor_next));
    // Only the light fields: cloning the whole `FuncDef` cloned its `Chunk` —
    // the entire compiled body, `sub_chunks` and all — on every single call.
    // The chunk is now reached once per pooled VM, in the two arms below.
    let (params, is_generator, is_async, is_arrow_def, def_name) = with_host(|h| {
        let d = &h.funcs[fv.def_id];
        (
            d.params.clone(),
            d.is_generator,
            d.is_async,
            d.is_arrow,
            d.name.clone(),
        )
    });
    // The name a stack frame shows: the definition's own, else the one the
    // function value was given (`{ m() {} }`, `const f = () => {}`).
    let def_name = match (&callee, def_name.is_empty()) {
        (Some(c), true) => with_host(|h| h.callable_name(c)),
        _ => def_name,
    };
    let env = new_env(fv.env.clone());
    // Bind the simple/rest arg slots; destructuring + defaults run in the body
    // prologue (compiled ahead of the user statements).
    let fn_is_sloppy = with_host(|h| !h.funcs.get(fv.def_id).is_some_and(|d| d.strict));
    bind_params(
        &env,
        &params,
        args,
        is_arrow_def,
        callee.as_ref(),
        fn_is_sloppy && !is_arrow_def,
    );
    // Arrow functions capture `this` lexically; regular functions receive it.
    let mut this_val = if fv.is_arrow { fv.this.clone() } else { this };
    let new_target = if fv.is_arrow {
        fv.new_target.clone()
    } else {
        new_target
    };
    // 10.2.1.2 OrdinaryCallBindThis: in SLOPPY mode an absent or nullish `this`
    // becomes the global object. Only a strict function keeps `undefined`, and
    // an arrow has no `this` of its own to substitute. Leaving it undefined
    // meant a plain `f()`, a detached method, a callback and `f.call(null)` all
    // saw `undefined` where node sees `globalThis`.
    let sloppy_this = !fv.is_arrow
        && !with_host(|h| h.funcs.get(fv.def_id).is_some_and(|d| d.strict))
        && match &this_val {
            None => true,
            Some(v) => matches!(v, Value::Undef) || with_host(|h| h.is_null(v)),
        };
    if sloppy_this {
        this_val = Some(with_host(|h| h.global_object()));
    } else if !fv.is_arrow && !with_host(|h| h.funcs.get(fv.def_id).is_some_and(|d| d.strict)) {
        // The other half of OrdinaryCallBindThis: a SLOPPY function boxes a
        // primitive `this` with `ToObject`, so `f.call(5)` sees a `Number`
        // wrapper rather than the number. Only strict mode passes it through.
        if let Some(t) = this_val.clone() {
            let boxed = crate::builtins::to_object(&t);
            this_val = Some(boxed);
        }
    }
    // A generator function does not run its body on call — it returns a suspended
    // generator over the already-bound frame.
    if is_generator {
        let chunk = with_host(|h| h.funcs[fv.def_id].chunk.clone());
        let strict = with_host(|h| h.funcs.get(fv.def_id).is_some_and(|d| d.strict));
        let gen = make_generator(chunk, env, this_val, fv, strict, Some(def_name.clone()));
        if is_async {
            if let Some(JsObj::Generator { id }) = with_host(|h| h.get(&gen).cloned()) {
                with_host(|h| h.generators[id as usize].async_gen = true);
            }
        }
        let proto = match &callee {
            Some(f) => crate::builtins::generator_instance_proto(f),
            None => with_host(|h| {
                h.ensure_native_protos();
                h.native_proto(if is_async {
                    "AsyncGenerator"
                } else {
                    "Generator"
                })
            }),
        };
        if let Some(p) = proto {
            with_host(|h| h.set_proto(&gen, p));
        }
        return Ok(gen);
    }
    // An async function runs on a coroutine and returns a Promise: it executes
    // synchronously up to the first `await`, then continues via microtasks.
    if is_async {
        let chunk = with_host(|h| h.funcs[fv.def_id].chunk.clone());
        let strict = with_host(|h| h.funcs.get(fv.def_id).is_some_and(|d| d.strict));
        let gen = make_generator(chunk, env, this_val, fv, strict, Some(def_name.clone()));
        return Ok(run_async(gen));
    }
    // Resolved BEFORE the borrow below: reading the function table re-enters
    // the host, and doing it inside the frame-push closure double-borrows.
    let fn_strict = with_host(|h| h.funcs.get(fv.def_id).is_some_and(|d| d.strict));
    with_host(|h| {
        h.settle_op_pos();
        h.frames.push(Frame {
            base_env: env.clone(),
            env,
            this_obj: this_val,
            new_target,
            home_class: fv.home_class.clone(),
            home_static: fv.home_static,
            home_object: fv.home_object.clone(),
            strict: fn_strict,
            line: 0,
            pos: 0,
            arrow: fv.is_arrow,
            owner: Some(def_name),
            is_module: false,
            this_state: if derived_ctor {
                ThisState::Pending
            } else {
                ThisState::Plain
            },
        })
    });
    let r = run_chunk_keyed(func_key(fv.def_id), || {
        with_host(|h| h.funcs[fv.def_id].chunk.clone())
    });
    let (sig, this_state) = with_host(|h| {
        let frame = h.frames.pop();
        clear_op_pos();
        (h.signal.take(), frame.map(|f| f.this_state))
    });
    let ret = match r {
        Err(e) => return Err(e),
        Ok(_) => match sig {
            Some(Signal::Return(v)) => v,
            _ => Value::Undef,
        },
    };
    // 10.2.2 [[Construct]] steps 10-12 for a derived constructor: an object
    // return wins; any other non-undefined return is a TypeError; and falling
    // off the end (or `return;`) needs `this` to have been bound by `super()`.
    if derived_ctor && !returns_object(&ret) {
        if !matches!(ret, Value::Undef) {
            return Err(type_error(
                "Derived constructors may only return object or undefined",
            ));
        }
        if this_state == Some(ThisState::Pending) {
            return Err(this_before_super_error());
        }
    }
    Ok(ret)
}

/// Bind positional args into a fresh call environment. The compiler emits the
/// param names in `def.params`; a `...rest` slot collects the tail as an array.
fn bind_params(
    env: &Env,
    params: &[ParamSlot],
    args: Vec<Value>,
    is_arrow: bool,
    callee: Option<&Value>,
    sloppy: bool,
) {
    let mut vars = VarMap::default();
    let mut i = 0;
    for slot in params {
        if slot.rest {
            let rest: Vec<Value> = args.get(i..).map(|s| s.to_vec()).unwrap_or_default();
            let arr = with_host(|h| h.new_array(rest));
            vars.insert(slot.name.clone(), arr);
        } else {
            let v = args.get(i).cloned().unwrap_or(Value::Undef);
            vars.insert(slot.name.clone(), v);
            i += 1;
        }
    }
    // `arguments` array (simple approximation — see BUGS.md: it is a real
    // Array, not an Arguments exotic). An ARROW function never gets one:
    // `FunctionDeclarationInstantiation` (10.2.11) creates the binding only for
    // a non-arrow, so `arguments` inside an arrow resolves lexically to the
    // enclosing function's. Binding an empty one here made
    // `function f(){ const g = () => [...arguments]; }` see zero args.
    if !is_arrow {
        let args_arr = with_host(|h| {
            let a = h.new_array(args);
            // Marked so it can be told apart from an ordinary array: node's
            // `arguments` is an exotic, and without the mark
            // `Array.isArray(arguments)` was true, the brand was
            // `[object Array]` and `util.types.isArgumentsObject` was false.
            // The backing representation stays an Array, which is what keeps
            // indices, `length`, spread and `for-of` working.
            h.set_fn_prop(&a, "@@arguments", Value::Bool(true));
            // `callee` is the function itself in SLOPPY code (it is a poison
            // pill only in strict, which the read path handles). It read back
            // `undefined`, so the pre-`class` self-reference idiom
            // `(function(){ arguments.callee })` found nothing.
            if let Some(f) = callee {
                if sloppy {
                    h.set_fn_prop(&a, "@@callee", f.clone());
                }
            }
            a
        });
        vars.entry("arguments".to_string()).or_insert(args_arr);
    }
    env.borrow_mut().vars = vars;
}

/// Construct an instance with `new` — creates a fresh object, binds it as
/// `this`, runs the constructor, and returns the object (unless the constructor
/// returns its own object).
pub fn construct(ctor: &Value, args: Vec<Value>) -> Result<Value, String> {
    construct_nt(ctor, args, ctor.clone())
}

/// `new` with an explicit `new.target` (differs from `ctor` when a derived class
/// calls `super(...)` — the target stays the originally-`new`ed class).
pub fn construct_nt(ctor: &Value, args: Vec<Value>, new_target: Value) -> Result<Value, String> {
    // `new proxy(…)` runs the `construct` trap (or forwards to the target).
    if with_host(|h| h.kind_of(ctor)) == Some(ObjKind::Proxy) {
        if !is_constructor(ctor) {
            return Err(not_a_constructor(ctor));
        }
        return crate::proxy::construct(ctor, args, &new_target)
            .map(|r| r.expect("kind_of said Proxy"));
    }
    let obj = with_host(|h| h.get(ctor).cloned());
    match obj {
        Some(JsObj::Class(_)) => construct_class(ctor, args, new_target),
        Some(JsObj::Func(fv)) => {
            // Only an ORDINARY function has a `[[Construct]]` slot. An arrow, a
            // `function*` and an `async function` are callable but not
            // constructable (10.2.2 is installed only for the ordinary case), so
            // `new` on one is a TypeError — node-js instead ran the body and
            // handed back a half-built instance (for a generator, an object whose
            // constructor had returned a suspended generator).
            let non_ctor = with_host(|h| {
                h.funcs
                    .get(fv.def_id)
                    // A MethodDefinition is in the same boat: `new ({m(){}}).m()`
                    // is `TypeError: o.m is not a constructor` on node v26.7.0,
                    // which is also why a method owns no `prototype`.
                    .map(|d| d.is_generator || d.is_async || d.is_method)
                    .unwrap_or(false)
            });
            if fv.is_arrow || non_ctor {
                return Err(not_a_constructor(ctor));
            }
            // A plain constructor function: instance delegates to `fn.prototype`
            // (auto-created with a `.constructor` back-link if not yet accessed).
            let inst = with_host(|h| {
                let o = h.new_object(IndexMap::new());
                let proto = h.fn_prop(ctor, "prototype").unwrap_or_else(|| {
                    let p = h.new_object(IndexMap::new());
                    if let Some(JsObj::Object(pp)) = h.get_mut(&p) {
                        pp.insert("constructor".to_string(), ctor.clone());
                    }
                    // `F.prototype.constructor` is non-enumerable in JS.
                    h.hide_prop(&p, "constructor");
                    h.set_fn_prop(ctor, "prototype", p.clone());
                    p
                });
                h.set_proto(&o, proto);
                o
            });
            let r = run_user_func_nt(&fv, args, Some(inst.clone()), Some(new_target))?;
            if returns_object(&r) {
                Ok(r)
            } else {
                Ok(inst)
            }
        }
        Some(JsObj::Builtin(name)) => crate::builtins::construct_builtin(&name, args),
        Some(JsObj::BoundFunc {
            target, args: pre, ..
        }) => {
            let mut all = pre;
            all.extend(args);
            construct_nt(&target, all, new_target)
        }
        _ => Err(not_a_constructor(ctor)),
    }
}

/// `IsConstructor` (7.2.4): whether `v` has a `[[Construct]]` slot. An arrow, a
/// generator, an async function and a method are callable but not constructors;
/// a bound function and a proxy follow their target. Builtins have no slot
/// table here, so one counts when its last name segment is capitalised: a global
/// (`Map`, `Symbol`) or a module class (`http.Server`), not a namespaced static
/// (`Math.max`) or a lowercase function.
pub(crate) fn is_constructor(v: &Value) -> bool {
    match with_host(|h| h.get(v).cloned()) {
        Some(JsObj::Class(_)) => true,
        Some(JsObj::Func(fv)) => {
            !fv.is_arrow
                && !with_host(|h| {
                    h.funcs
                        .get(fv.def_id)
                        .map(|d| d.is_generator || d.is_async || d.is_method)
                        .unwrap_or(false)
                })
        }
        Some(JsObj::BoundFunc { target, .. }) => is_constructor(&target),
        // A module's class export (`http.Server`, `net.Socket`) is namespaced
        // but capitalised; a namespaced static (`Math.max`, `Buffer.from`) is not.
        Some(JsObj::Builtin(name)) => name
            .rsplit('.')
            .next()
            .is_some_and(|last| last.chars().next().is_some_and(|c| c.is_ascii_uppercase())),
        // A proxy is a constructor exactly when its target is (10.5.14 step 8).
        Some(JsObj::Proxy { target, .. }) => is_constructor(&target),
        _ => false,
    }
}

/// `TypeError: <callee> is not a constructor`.
///
/// V8 names the callee by its SOURCE TEXT (`new g()` reports `g`, `new o.m()`
/// reports `o.m`); node-js keeps no spans, so a named callable is reported by
/// its name — the same string in the common case — and anything else by its
/// value.
pub(crate) fn not_a_constructor(ctor: &Value) -> String {
    let name = with_host(|h| match h.callable_name(ctor) {
        n if n.is_empty() => h.str_of(ctor),
        n => n,
    });
    type_error(&format!("{name} is not a constructor"))
}

/// Whether a constructor's return value is an object (so `new` yields it instead
/// of the fresh instance): anything but a primitive, a Proxy, Promise or
/// function included.
fn returns_object(r: &Value) -> bool {
    with_host(|h| !is_primitive(h, r))
}

/// Construct a `class` instance: allocate the object linked to `C.prototype`,
/// run field initializers + the constructor (which may call `super(...)`).
fn construct_class(
    class_val: &Value,
    args: Vec<Value>,
    new_target: Value,
) -> Result<Value, String> {
    let cv = match with_host(|h| h.get(class_val).cloned()) {
        Some(JsObj::Class(c)) => c,
        _ => return Err(type_error("not a class")),
    };
    // Resolve the prototype of the *most-derived* class being `new`ed, so an
    // instance created through a `super()` chain still delegates to the leaf
    // prototype (correct method resolution).
    let leaf_proto = match with_host(|h| h.get(&new_target).cloned()) {
        Some(JsObj::Class(c)) => c.proto.clone(),
        _ => cv.proto.clone(),
    };
    let inst = with_host(|h| {
        let o = h.new_object(IndexMap::new());
        h.set_proto(&o, leaf_proto.clone());
        o
    });
    // A `super()` deeper in may substitute the instance; the previous value is
    // restored so a `new` inside a constructor body cannot be mistaken for one.
    let saved = with_host(|h| h.swap_super_replacement(None));
    let ran = run_class_ctor(class_val, &cv, &inst, args, &new_target);
    let substituted = with_host(|h| {
        let s = h.take_super_replacement();
        h.swap_super_replacement(saved);
        s
    });
    // A constructor that returns an object replaces the instance (`new`
    // semantics); failing that, whatever `super()` substituted for it.
    match ran? {
        Some(obj) if returns_object(&obj) => Ok(obj),
        _ => Ok(substituted.unwrap_or(inst)),
    }
}

/// Run one class's field initializers then its constructor on an existing
/// instance. Returns the constructor's explicit object return (if any). For a
/// base class this is the whole init; for a derived class the constructor body
/// reaches `super(...)` which recurses into the parent.
fn run_class_ctor(
    class_val: &Value,
    cv: &ClassVal,
    inst: &Value,
    args: Vec<Value>,
    new_target: &Value,
) -> Result<Option<Value>, String> {
    // A derived class must run its fields AFTER super() returns; SUPER_CALL does
    // that. A base class initializes fields before the constructor body.
    if cv.parent.is_none() {
        init_fields(cv, inst)?;
    }
    match &cv.ctor {
        Some(ctor_fn) => {
            let fv = match with_host(|h| h.get(ctor_fn).cloned()) {
                Some(JsObj::Func(f)) => f,
                _ => return Err(type_error("class constructor is not a function")),
            };
            if cv.parent.is_some() {
                with_host(|h| h.mark_next_call_derived_ctor());
            }
            let r = run_user_func_nt(&fv, args, Some(inst.clone()), Some(new_target.clone()))?;
            return Ok(Some(r));
        }
        None => {
            // Default constructor: `constructor(...a){ super(...a); }` for a
            // derived class, empty for a base class.
            if cv.parent.is_some() {
                // A base constructor's returned object becomes the instance, so
                // the implicit `constructor(...a){ super(...a) }` hands it on.
                let parent =
                    with_host(|h| h.class_ctor_parent(class_val).unwrap_or_else(|| h.null()));
                if let Some(replacement) =
                    super_construct(&parent, args, inst, new_target, class_val)?
                {
                    init_fields(cv, &replacement)?;
                    return Ok(Some(replacement));
                }
                init_fields(cv, inst)?;
            }
        }
    }
    Ok(None)
}

/// `InitializeInstanceElements` (7.3.33): give `inst` the private methods and
/// accessors of class `cv`, then evaluate and define each field in order.
pub fn init_fields(cv: &ClassVal, inst: &Value) -> Result<(), String> {
    with_host(|h| {
        for (id, element) in &cv.private_methods {
            if !h.add_private(inst, *id, element.clone()) {
                return Err(type_error(&format!(
                    "Cannot initialize private methods of class {} twice on the same object",
                    h.private_names[*id as usize].class
                )));
            }
        }
        Ok(())
    })?;
    for (key, thunk, name_anon) in &cv.fields {
        init_one_field(inst, key, thunk, *name_anon)?;
    }
    Ok(())
}

/// Evaluate one instance-field initializer thunk and define the result on
/// `inst`.
///
/// `name_anon` carries 15.7.10's NamedEvaluation: `class C { f = function(){} }`
/// gives the function the name `f`. It is decided by the compiler from the
/// syntax, never from the value.
fn init_one_field(
    inst: &Value,
    key: &FieldKey,
    thunk: &Value,
    name_anon: bool,
) -> Result<(), String> {
    let val = invoke(thunk, Vec::new(), Some(inst.clone()))?;
    if name_anon {
        with_host(|h| {
            let text = match key {
                FieldKey::Public(name) => name.clone(),
                FieldKey::Private(id) => h.private_text(*id).to_string(),
            };
            let s = h.new_str(text);
            h.set_fn_prop(&val, "name", s);
        });
    }
    match key {
        FieldKey::Public(name) => define_public_field(inst, name, val),
        FieldKey::Private(id) => with_host(|h| {
            if h.add_private(inst, *id, PrivateElement::Field(val)) {
                return Ok(());
            }
            Err(type_error(&format!(
                "Cannot initialize {} twice on the same object",
                h.private_text(*id)
            )))
        }),
    }
}

/// `CreateDataPropertyOrThrow(inst, name, val)` for a public field. An ordinary
/// object with no attributes, accessors or integrity level of its own takes the
/// value directly; anything else goes through `[[DefineOwnProperty]]`.
fn define_public_field(inst: &Value, name: &str, val: Value) -> Result<(), String> {
    let plain = with_host(|h| {
        let Value::Obj(i) = inst else { return false };
        if h.prop_attrs.contains_key(i)
            || h.non_extensible.contains(i)
            || h.own_accessor(inst, name).is_some()
        {
            return false;
        }
        let Some(JsObj::Object(props)) = h.get_mut(inst) else {
            return false;
        };
        let is_new = !props.contains_key(name);
        props.insert(name.to_string(), val.clone());
        if is_new && array_index(name).is_some() {
            canonicalize_own_keys(props);
        }
        true
    });
    if plain {
        return Ok(());
    }
    let key = crate::proxy::key_value(name);
    let desc = with_host(|h| {
        let attrs = ["writable", "enumerable", "configurable"];
        let mut desc: IndexMap<String, Value> = IndexMap::new();
        desc.insert("value".into(), val);
        desc.extend(attrs.map(|a| (a.to_string(), Value::Bool(true))));
        h.new_object(desc)
    });
    crate::builtins::define_property_pub(inst, key, desc).map(|_| ())
}

/// The `TypeError` for reaching private name `id` through `recv`, which does
/// not carry it. A private method or accessor is found by its class's brand, so
/// V8 names the class; a private field names the member.
fn private_brand_error(h: &JsHost, recv: &Value, id: PrivateId, writing: bool) -> String {
    let name = &h.private_names[id as usize];
    let class = match name.class.as_str() {
        "" => "anonymous",
        c => c,
    };
    let nullish = h.is_nullish(recv);
    type_error(&match name.brand {
        brand::STATIC_METHOD => format!("Receiver must be class {class}"),
        brand::METHOD if nullish => format!(
            "Cannot read properties of {} (reading '{}')",
            h.str_of(recv),
            name.class
        ),
        brand::METHOD => format!("Receiver must be an instance of class {class}"),
        _ => {
            let (verb, prep, doing) = if writing {
                ("write", "to", "set")
            } else {
                ("read", "from", "read")
            };
            let text = &name.text;
            if nullish {
                let gerund = if writing { "setting" } else { "reading" };
                format!(
                    "Cannot {doing} properties of {} ({gerund} '{text}')",
                    h.str_of(recv)
                )
            } else {
                format!("Cannot {verb} private member {text} {prep} an object whose class did not declare it")
            }
        }
    })
}

/// `PrivateGet` (7.3.31): `recv.#x`.
pub fn private_get(recv: &Value, id: PrivateId) -> Result<Value, String> {
    let getter = with_host(|h| match h.private_element(recv, id) {
        Some(PrivateElement::Field(v) | PrivateElement::Method(v)) => Ok(Err(v.clone())),
        Some(PrivateElement::Accessor { get: Some(g), .. }) => Ok(Ok(g.clone())),
        Some(PrivateElement::Accessor { get: None, .. }) => Err(type_error(&format!(
            "'{}' was defined without a getter",
            h.private_text(id)
        ))),
        None => Err(private_brand_error(h, recv, id, false)),
    })?;
    match getter {
        Ok(getter) => invoke(&getter, Vec::new(), Some(recv.clone())),
        Err(value) => Ok(value),
    }
}

/// `PrivateSet` (7.3.32): `recv.#x = val`.
pub fn private_set(recv: &Value, id: PrivateId, val: Value) -> Result<(), String> {
    let setter = with_host(|h| match h.private_element(recv, id) {
        Some(PrivateElement::Field(_)) => {
            let Value::Obj(i) = recv else {
                unreachable!("only an object carries a private element")
            };
            h.private_elements
                .insert((*i, id), PrivateElement::Field(val.clone()));
            Ok(None)
        }
        Some(PrivateElement::Accessor { set: Some(s), .. }) => Ok(Some(s.clone())),
        Some(PrivateElement::Accessor { set: None, .. }) => Err(type_error(&format!(
            "'{}' was defined without a setter",
            h.private_text(id)
        ))),
        Some(PrivateElement::Method(_)) => Err(type_error(&format!(
            "Private method '{}' is not writable",
            h.private_text(id)
        ))),
        None => Err(private_brand_error(h, recv, id, true)),
    })?;
    match setter {
        Some(setter) => invoke(&setter, vec![val], Some(recv.clone())).map(|_| ()),
        None => Ok(()),
    }
}

/// Define a private method, accessor or static field of a class (`DEF_MEMBER`
/// under a private name). Static ones go on the constructor now; instance ones
/// wait in the class for [`init_fields`].
pub fn define_private_member(
    class_val: &Value,
    id: PrivateId,
    kind: i64,
    is_static: bool,
    func: Value,
) {
    with_host(|h| {
        if kind != member::STATIC_FIELD {
            h.set_home_class(&func, class_val, is_static);
        }
        let existing = if is_static {
            h.private_element(class_val, id).cloned()
        } else {
            match h.get(class_val) {
                Some(JsObj::Class(c)) => c
                    .private_methods
                    .iter()
                    .find(|(other, _)| *other == id)
                    .map(|(_, element)| element.clone()),
                _ => None,
            }
        };
        // A getter and a setter of one name are a single accessor.
        let (get, set) = match existing {
            Some(PrivateElement::Accessor { get, set }) => (get, set),
            _ => (None, None),
        };
        let element = match kind {
            member::GET => PrivateElement::Accessor {
                get: Some(func),
                set,
            },
            member::SET => PrivateElement::Accessor {
                get,
                set: Some(func),
            },
            member::STATIC_FIELD => PrivateElement::Field(func),
            _ => PrivateElement::Method(func),
        };
        match (is_static, class_val) {
            (true, Value::Obj(i)) => {
                h.private_elements.insert((*i, id), element);
            }
            _ => {
                if let Some(JsObj::Class(c)) = h.get_mut(class_val) {
                    c.private_methods.retain(|(other, _)| *other != id);
                    c.private_methods.push((id, element));
                }
            }
        }
    });
}

/// Run a parent constructor as part of `super(...)`: dispatch on the parent's
/// kind (class vs plain function vs builtin) using the existing instance.
/// Run the parent constructor against `inst`.
///
/// Returns the object the parent's `[[Construct]]` produced when that is NOT
/// `inst` — a base constructor is allowed to `return` one, and 15.7.15 makes it
/// the derived instance too. The caller rebinds `this` to it, so the rest of the
/// derived constructor writes to the object `new` will hand back.
pub fn super_construct(
    parent: &Value,
    args: Vec<Value>,
    inst: &Value,
    new_target: &Value,
    class_val: &Value,
) -> Result<Option<Value>, String> {
    // SuperCall 13.3.7.1 step 4: a `[[Prototype]]` that is not a constructor
    // is refused before it runs. A plain FUNCTION has to be
    // asked (an arrow or method is callable but has no `[[Construct]]`); a
    // null or ordinary-object parent falls to the last arm below.
    if matches!(with_host(|h| h.get(parent).cloned()), Some(JsObj::Func(_)))
        && !is_constructor(parent)
    {
        return Err(not_super_constructor(parent, class_val));
    }
    match with_host(|h| h.get(parent).cloned()) {
        Some(JsObj::Class(pcv)) => Ok(run_class_ctor(parent, &pcv, inst, args, new_target)?
            .filter(|r| returns_object(r) && !with_host(|h| h.strict_eq(r, inst)))),
        Some(JsObj::Func(fv)) => {
            let r = run_user_func_nt(&fv, args, Some(inst.clone()), Some(new_target.clone()))?;
            Ok(Some(r).filter(|r| returns_object(r) && !with_host(|h| h.strict_eq(r, inst))))
        }
        Some(JsObj::Builtin(name)) => {
            // A keyed collection fills itself through `this.set`/`this.add`,
            // looked up on the SUBCLASS instance, so the instance has to be the
            // collection before the first entry goes in.
            let init = args.first().filter(|a| !with_host(|h| h.is_nullish(a)));
            if let (true, Some(init)) = (
                matches!(name.as_str(), "Map" | "WeakMap" | "Set" | "WeakSet"),
                init,
            ) {
                let built = crate::builtins::construct_builtin(&name, Vec::new())?;
                become_exotic(inst, &built);
                crate::builtins::add_entries_via_adder(inst, &name, init)?;
                return Ok(None);
            }
            let built = crate::builtins::construct_builtin(&name, args)?;
            // An EXOTIC parent (`class A extends Array`) keeps its behaviour in
            // the heap variant, not in a property map, so copying own props
            // cannot carry it: the instance has to BECOME the built object.
            // Without this `new (class extends Array {})().push` was not a
            // function, and the same for Map, Set, RegExp, Promise and
            // Function — subclassing a builtin produced a plain object.
            if !become_exotic(inst, &built) {
                // An `Error` subclass is ordinary: its state IS own properties.
                adopt_own_props(inst, &built);
            }
            Ok(None)
        }
        // A Proxy parent (`class D extends new Proxy(B, {})`): `super(…)` is
        // `[[Construct]]` on the proxy, so the `construct` trap runs (or forwards
        // to the target). node-js initializes an ALREADY-allocated `inst` rather
        // than adopting the constructor's return value, so what the proxy built
        // is moved across — the same move the builtin arm makes. A BOUND parent
        // (`extends f.bind(null)`, or a class re-parented onto one) is
        // `[[Construct]]` on the bound function the same way.
        Some(JsObj::Proxy { .. }) | Some(JsObj::BoundFunc { .. }) => {
            let built = construct_nt(parent, args, new_target.clone())?;
            if !become_exotic(inst, &built) {
                adopt_own_props(inst, &built);
            }
            Ok(None)
        }
        _ => Err(not_super_constructor(parent, class_val)),
    }
}

/// V8's `Runtime_ThrowNotSuperConstructor` wording: the parent is named by its
/// function name (`null` when it has none or IS `null`), any other object by
/// `NoSideEffectsToString`; a class with no name reads `anonymous class`.
fn not_super_constructor(parent: &Value, class_val: &Value) -> String {
    // The class's own name: `ClassVal.name` for a declaration, the `name`
    // property NamedEvaluation gave an anonymous class expression
    // (`const C = class extends null {}` reads `C`).
    let class_name = match with_host(|h| h.get(class_val).cloned()) {
        Some(JsObj::Class(c)) if !c.name.is_empty() => c.name,
        _ => with_host(|h| h.fn_prop(class_val, "name").and_then(|n| h.as_str(&n)))
            .unwrap_or_default(),
    };
    let super_name = if with_host(|h| h.is_null(parent)) {
        String::new()
    } else if with_host(|h| is_callable(h, parent)) {
        crate::builtins::get_property(parent, "name")
            .ok()
            .and_then(|n| with_host(|h| h.as_str(&n)))
            .unwrap_or_default()
    } else {
        crate::builtins::no_side_effects_string_pub(parent)
    };
    let super_name = if super_name.is_empty() {
        "null"
    } else {
        super_name.as_str()
    };
    if class_name.is_empty() {
        type_error(&format!(
            "Super constructor {super_name} of anonymous class is not a constructor"
        ))
    } else {
        type_error(&format!(
            "Super constructor {super_name} of {class_name} is not a constructor"
        ))
    }
}

/// Move `built`'s own properties (and their attributes) onto `inst`. Used where
/// a parent constructor produces a fresh object but node-js's class model has
/// already allocated the instance `this` is bound to.
/// Replace `inst`'s heap object with `built`'s, so an instance whose class
/// extends a builtin EXOTIC really is one.
///
/// `inst` keeps its identity and its prototype link — the leaf class's
/// prototype, which is what method resolution and `instanceof` walk — while its
/// contents become the exotic the parent constructor produced. The side tables
/// keyed by heap index (array holes, property attributes, the fn-prop table)
/// move across with it.
///
/// Returns false for a variant whose state is ordinary own properties
/// (`Error`), which the caller copies instead.
fn become_exotic(inst: &Value, built: &Value) -> bool {
    let exotic = matches!(
        with_host(|h| h.get(built).cloned()),
        Some(JsObj::Array(_))
            | Some(JsObj::Map { .. })
            | Some(JsObj::Set { .. })
            | Some(JsObj::RegExp(_))
            | Some(JsObj::Promise { .. })
            | Some(JsObj::Func(_))
            | Some(JsObj::Str(_))
            | Some(JsObj::BigInt(_))
            | Some(JsObj::Symbol { .. })
    );
    if !exotic {
        return false;
    }
    let (Value::Obj(dst), Value::Obj(src)) = (inst, built) else {
        return false;
    };
    let (dst, src) = (*dst, *src);
    with_host(|h| {
        if let Some(obj) = h.get(built).cloned() {
            if let Some(slot) = h.get_mut(inst) {
                *slot = obj;
            }
        }
        h.move_index_state(src, dst);
    });
    true
}

fn adopt_own_props(inst: &Value, built: &Value) {
    let entries: Vec<(String, Value)> = with_host(|h| match h.get(built) {
        Some(JsObj::Object(p)) => p.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => Vec::new(),
    });
    with_host(|h| {
        let keys: Vec<String> = entries.iter().map(|(k, _)| k.clone()).collect();
        if let Some(JsObj::Object(props)) = h.get_mut(inst) {
            for (k, v) in entries {
                props.insert(k, v);
            }
            canonicalize_own_keys(props);
        }
        // The copied slots keep the attributes the source gave them, so
        // `class E extends Error` instances hide `message`/`stack` too.
        for k in keys {
            let a = h.prop_attrs(built, &k);
            h.set_prop_attrs(inst, &k, a);
        }
    });
}

// ── class construction (runtime) ─────────────────────────────────────────────

/// Build a class constructor value from its parts. The compiler emits (via
/// `MKCLASS`) the evaluated parent (or undefined) and the constructor closure (or
/// undefined for a default constructor); methods/getters/setters/statics/fields
/// are installed afterward by `DEF_MEMBER`/`DEF_FIELD`.
pub fn build_class(name: &str, parent: Value, ctor: Value, source_def: Option<usize>) -> Value {
    // A Proxy parent (`class D extends new Proxy(B, {})`): `D.prototype`'s
    // `[[Prototype]]` is `Get(parent, "prototype")` — a read that runs the `get`
    // trap and so re-enters the host, which the borrow below cannot allow.
    // Without it the link fell back to `Object.prototype` and every inherited
    // method went missing. The `CLASS_HERITAGE` check already performed that
    // Get for a script-made parent, so its result is reused rather than the
    // trap or getter being run a second time.
    let fetched = with_host(|h| {
        h.heritage_proto
            .take()
            .filter(|(p, _)| h.strict_eq(p, &parent))
            .map(|(_, proto)| proto)
    });
    let proxy_parent_proto = fetched.or_else(|| {
        (with_host(|h| h.kind_of(&parent)) == Some(ObjKind::Proxy))
            .then(|| crate::builtins::get_property(&parent, "prototype").ok())
            .flatten()
    });
    with_host(|h| {
        let parent_opt = if matches!(parent, Value::Undef) {
            None
        } else {
            Some(parent.clone())
        };
        // The class prototype delegates to the parent's prototype (or
        // Object.prototype for a base class). Extending a builtin error links to
        // that error's prototype so `instanceof Error` holds for the subclass.
        let parent_proto = match &parent_opt {
            // `class N extends null`: protoParent is null (15.7.14 step 6.b), so
            // `N.prototype` inherits nothing — not even `Object.prototype`.
            Some(p) if h.is_null(p) => h.null(),
            Some(_) if proxy_parent_proto.is_some() => {
                proxy_parent_proto.clone().expect("checked is_some")
            }
            Some(p) => match h.get(p).cloned() {
                Some(JsObj::Class(pc)) => pc.proto.clone(),
                Some(JsObj::Builtin(bn)) => {
                    h.ensure_error_protos();
                    h.ensure_native_protos();
                    // `class S extends String {}` links to the REAL
                    // `String.prototype`, the same way an error subclass links
                    // to its error prototype. Without it `S.prototype`'s
                    // `[[Prototype]]` fell back to `Object.prototype`, so
                    // `new S("hi") instanceof String` read false and
                    // `String(new S("hi"))` reported `[object String]` instead
                    // of `hi`.
                    // `ensure_ctor_proto`, not `native_proto`: a stdlib class's
                    // prototype is built on first use, and `class AC extends
                    // AbortController {}` declared before any instance existed
                    // found none and fell back to `Object.prototype`, so
                    // `new AC().signal` read `undefined`.
                    error_proto_of(h, &bn)
                        .or_else(|| h.ensure_ctor_proto(&bn))
                        .or_else(|| h.fn_prop(p, "prototype"))
                        .unwrap_or_else(|| h.object_proto())
                }
                _ => h
                    .fn_prop(p, "prototype")
                    .unwrap_or_else(|| h.object_proto()),
            },
            None => h.object_proto(),
        };
        let proto = h.new_object(IndexMap::new());
        h.set_proto(&proto, parent_proto);
        let ctor_opt = (!matches!(ctor, Value::Undef)).then(|| ctor.clone());
        let cval = ClassVal {
            name: name.to_string(),
            ctor: ctor_opt,
            parent: parent_opt,
            proto: proto.clone(),
            statics: IndexMap::new(),
            fields: Vec::new(),
            private_methods: Vec::new(),
            source_def,
        };
        let class_val = h.alloc(JsObj::Class(cval));
        // Give the constructor closure its home class (for `super`).
        if let Some(JsObj::Func(f)) = h.get_mut(&ctor) {
            f.home_class = Some(class_val.clone());
        }
        // Link prototype → class (for instance display + `constructor`), and give
        // the class its own `prototype` fn-prop so `C.prototype` reads work.
        h.tag_proto_class(&proto, class_val.clone());
        h.set_fn_prop(&class_val, "prototype", proto.clone());
        // `Class.prototype.constructor === Class`.
        if let Some(JsObj::Object(p)) = h.get_mut(&proto) {
            p.insert("constructor".to_string(), class_val.clone());
        }
        h.hide_prop(&proto, "constructor");
        class_val
    })
}

/// Install a method / getter / setter on a class (`DEF_MEMBER`). `kind` is a
/// `member::*` tag; `is_static` targets the constructor side.
pub fn define_member(class_val: &Value, name: &str, kind: i64, is_static: bool, func: Value) {
    with_host(|h| {
        // A function held by a static FIELD is only a value there.
        if kind != member::STATIC_FIELD {
            h.set_home_class(&func, class_val, is_static);
        }
        // Static members live on the constructor (fn-props / static accessors);
        // instance members on the prototype.
        let target = if is_static {
            class_val.clone()
        } else {
            match h.get(class_val) {
                Some(JsObj::Class(c)) => c.proto.clone(),
                _ => return,
            }
        };
        match kind {
            member::GET => h.set_accessor(&target, name, Some(func), None),
            member::SET => h.set_accessor(&target, name, None, Some(func)),
            _ => {
                // A static field is enumerable (`Object.keys(C)` lists it) unlike
                // a method, so it must not reach the `hide_prop` below.
                if kind == member::STATIC_FIELD {
                    if let Some(JsObj::Class(c)) = h.get_mut(class_val) {
                        c.statics.insert(name.to_string(), func.clone());
                    }
                    h.remove_accessor(class_val, name);
                    h.set_fn_prop(class_val, name, func);
                    h.set_prop_attrs(class_val, name, PropAttrs::default());
                    return;
                }
                if is_static {
                    if let Some(JsObj::Class(c)) = h.get_mut(class_val) {
                        c.statics.insert(name.to_string(), func.clone());
                    }
                    h.set_fn_prop(class_val, name, func);
                } else if let Some(JsObj::Object(p)) = h.get_mut(&target) {
                    p.insert(name.to_string(), func);
                }
            }
        }
        // Class methods and accessors are non-enumerable (ES2015 ClassDefinition-
        // Evaluation), so `for (k in instance)` walking the prototype chain never
        // yields them and `Object.keys(C.prototype)` is empty.
        h.hide_prop(&target, name);
    });
}

/// Register an instance-field initializer thunk on a class (`DEF_FIELD`).
pub fn define_field(class_val: &Value, key: FieldKey, thunk: Value, name_anon: bool) {
    with_host(|h| {
        // `super.x` in an initializer resolves as in an instance method.
        h.set_home_class(&thunk, class_val, false);
        if let Some(JsObj::Class(c)) = h.get_mut(class_val) {
            c.fields.push((key, thunk, name_anon));
        }
    });
}

/// The `[[Prototype]]` object a constructor value hands to its instances
/// (`Ctor.prototype`), for `instanceof`.
fn ctor_prototype(h: &JsHost, ctor: &Value) -> Option<Value> {
    match h.get(ctor) {
        Some(JsObj::Class(c)) => Some(c.proto.clone()),
        Some(JsObj::Func(_)) => h.fn_prop(ctor, "prototype"),
        // A builtin's prototype lives in one of two registries: the error
        // prototypes, or the native exotic prototypes (`Buffer.prototype`,
        // `Uint8Array.prototype`). Consulting only the first made `instanceof`
        // blind to the real `Buffer.prototype → Uint8Array.prototype` chain, so
        // `Buffer.prototype instanceof Uint8Array` read false even though the
        // link was there — the instance case only passed via a native-tag
        // special case, which a prototype object does not carry.
        Some(JsObj::Builtin(name)) => h
            .error_protos
            .get(name)
            .or_else(|| h.native_protos.get(name))
            .cloned(),
        Some(JsObj::BoundFunc { target, .. }) => ctor_prototype(h, &target.clone()),
        _ => None,
    }
}

/// `ctor.prototype` in the SAME representation `builtins::prototype_of` yields,
/// so a chain walk driven by that function can compare the two with `strict_eq`.
///
/// `ctor_prototype` answers only for the constructors whose prototype object
/// really exists on the heap (classes, user functions, the error and native
/// exotics). A bare builtin like `Object`/`Array` has none there — its instances
/// report `h.object_proto()` / a `Builtin("<C>.prototype")` handle — so this
/// mirrors that fallback rather than reporting "no prototype" and failing every
/// comparison.
fn walk_target_prototype(ctor: &Value) -> Option<Value> {
    if let Some(p) = with_host(|h| ctor_prototype(h, ctor)) {
        return Some(p);
    }
    let name = with_host(|h| match h.get(ctor) {
        Some(JsObj::Builtin(n)) => Some(n.clone()),
        _ => None,
    })?;
    if name == "Object" {
        return Some(with_host(|h| h.object_proto()));
    }
    Some(with_host(|h| {
        h.alloc(JsObj::Builtin(format!("{name}.prototype")))
    }))
}

/// V8's "not a function" wording for a value that was expected to be callable.
/// A number/string/boolean is named WITH its value (`number 1 is not a
/// function`, `string "s" is not a function`); every other type is named by type
/// alone (`object is not a function`, `symbol is not a function`).
pub fn not_a_function_message(v: &Value) -> String {
    with_host(|h| match v {
        Value::Undef => "undefined is not a function".into(),
        Value::Bool(b) => format!("boolean {b} is not a function"),
        Value::Int(_) | Value::Float(_) => format!("number {} is not a function", h.str_of(v)),
        Value::Str(s) => format!("string \"{s}\" is not a function"),
        Value::Obj(_) => match h.get(v) {
            Some(JsObj::Str(s)) => format!("string \"{s}\" is not a function"),
            Some(JsObj::Symbol { .. }) => "symbol is not a function".into(),
            Some(JsObj::BigInt(_)) => "bigint is not a function".into(),
            _ => "object is not a function".into(),
        },
        _ => "object is not a function".into(),
    })
}

/// `obj instanceof ctor` — walk `obj`'s prototype chain looking for
/// `ctor.prototype`.
pub fn instance_of(obj: &Value, ctor: &Value) -> Result<bool, String> {
    // 13.10.2 InstanceofOperator step 3: a `Symbol.hasInstance` method on the
    // right-hand side REPLACES the prototype-chain walk entirely, and it is
    // consulted before the callability check — which is why a plain (uncallable)
    // object that defines it is a legal `instanceof` right-hand side.
    if matches!(ctor, Value::Obj(_)) {
        // `class C { static [Symbol.hasInstance](){} }` and a method defined on a
        // plain function both land in the fn-prop side table (which
        // `class_static` reads, following the `extends` chain), NOT in an object
        // property map — so consulting only `lookup_chain` would find the object
        // literal form and silently miss the two forms V8 users actually write.
        let handler = match with_host(|h| h.class_static(ctor, "@@hasInstance")) {
            Some(f) => Some(f),
            None => protocol_lookup(ctor, "@@hasInstance")?,
        };
        // GetMethod (7.3.11) treats only `undefined`/`null` as "absent"; anything
        // else that is not callable is a TypeError, so a data property here does
        // NOT fall back to the prototype walk.
        match handler {
            Some(f) if with_host(|h| is_callable(h, &f)) => {
                let r = invoke(&f, vec![obj.clone()], Some(ctor.clone()))?;
                return Ok(with_host(|h| h.truthy(&r)));
            }
            Some(f)
                if !matches!(f, Value::Undef)
                    && !with_host(|h| matches!(h.get(&f), Some(JsObj::Null))) =>
            {
                return Err(type_error(&not_a_function_message(&f)));
            }
            _ => {}
        }
    }
    ordinary_has_instance(obj, ctor, true)
}

/// `OrdinaryHasInstance(C, O)` (7.3.21) behind `instanceof`: the
/// prototype-chain walk with no `Symbol.hasInstance` lookup. `validate_rhs` is
/// the operator's own step 4 — a right-hand side that is not callable is a
/// TypeError; reached through `Function.prototype[Symbol.hasInstance]` instead,
/// a non-callable `C` is simply `false`.
pub fn ordinary_has_instance(
    obj: &Value,
    ctor: &Value,
    validate_rhs: bool,
) -> Result<bool, String> {
    // 13.10.2 InstanceofOperator validates the RIGHT-hand side FIRST, so
    // `1 instanceof 3` throws even though the left side could never match.
    // Returning early on the left side skipped that check entirely.
    let ctor_callable = with_host(|h| {
        matches!(
            h.get(ctor),
            Some(JsObj::Func(_))
                | Some(JsObj::Class(_))
                | Some(JsObj::Builtin(_))
                | Some(JsObj::BoundFunc { .. })
        ) || (h.kind_of(ctor) == Some(ObjKind::Proxy) && is_callable(h, ctor))
    });
    if !ctor_callable && !validate_rhs {
        return Ok(false);
    }
    if !ctor_callable {
        // V8 has TWO messages here and they are not interchangeable: a primitive
        // right-hand side is "not an object", an object that is merely not
        // callable is "not callable". Only the second was implemented, so
        // `1 instanceof 3` reported nothing at all.
        return Err(type_error(if with_host(|h| !is_primitive(h, ctor)) {
            "Right-hand side of 'instanceof' is not callable"
        } else {
            "Right-hand side of 'instanceof' is not an object"
        }));
    }
    // A non-object left-hand side is never an instance — but only after the
    // right-hand side has been validated above.
    if !matches!(obj, Value::Obj(_)) {
        return Ok(false);
    }
    // A callable PROXY right-hand side: step 4 reads `Get(C, "prototype")`
    // through the handler, then walks O's `[[GetPrototypeOf]]` chain. None of
    // the structural arms below know a proxy, so `x instanceof new Proxy(F, {})`
    // was always false.
    if with_host(|h| h.kind_of(ctor)) == Some(ObjKind::Proxy) {
        let target = crate::builtins::get_property(ctor, "prototype")?;
        if with_host(|h| is_primitive(h, &target)) {
            let shown = with_host(|h| h.str_of(&target));
            return Err(type_error(&format!(
                "Function has non-object prototype '{shown}' in instanceof check"
            )));
        }
        let mut cur = obj.clone();
        for _ in 0..10_000 {
            cur = match crate::proxy::get_prototype_of(&cur)? {
                Some(p) => p,
                None => crate::builtins::prototype_of(&cur),
            };
            if matches!(cur, Value::Undef) || with_host(|h| h.is_null(&cur)) {
                return Ok(false);
            }
            if with_host(|h| h.strict_eq(&cur, &target)) {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    // A Proxy shares no heap variant with its target, so the structural arms
    // below would misclassify it. 10.5.3 says `OrdinaryHasInstance` walks
    // `[[GetPrototypeOf]]`, i.e. the handler's `getPrototypeOf` trap — run that
    // walk here, which also gives a custom trap the final say.
    if with_host(|h| h.kind_of(obj)) == Some(ObjKind::Proxy) {
        with_host(|h| {
            h.ensure_error_protos();
            h.ensure_native_protos();
        });
        let Some(target) = walk_target_prototype(ctor) else {
            return Ok(false);
        };
        let mut cur = crate::proxy::get_prototype_of(obj)?.unwrap_or(Value::Undef);
        for _ in 0..100 {
            if matches!(cur, Value::Undef) || with_host(|h| h.is_null(&cur)) {
                return Ok(false);
            }
            if with_host(|h| h.strict_eq(&cur, &target)) {
                return Ok(true);
            }
            cur = crate::builtins::prototype_of(&cur);
        }
        return Ok(false);
    }
    // Builtin constructors whose instances aren't prototype-linked in our model
    // (arrays/plain objects/functions) get a structural instanceof.
    if let Some(JsObj::Builtin(name)) = with_host(|h| h.get(ctor).cloned()) {
        // …but an object whose chain PASSES THROUGH the intrinsic prototype is
        // an instance regardless of its own kind, which is the whole of the ES5
        // subclassing pattern: `F.prototype = Object.create(Array.prototype)`
        // makes `new F() instanceof Array` true. A structural test alone said
        // false.
        if crate::builtins::chain_intrinsic_ctors_pub(obj).contains(&name.as_str()) {
            return Ok(true);
        }
        let kind = with_host(|h| h.get(obj).cloned());
        match name.as_str() {
            "Array" => return Ok(matches!(kind, Some(JsObj::Array(_)))),
            "Function" => return Ok(with_host(|h| is_callable(h, obj))),
            // Map/Set/Promise instances are distinct heap variants, not
            // prototype-linked, so match them structurally (a WeakMap/WeakSet is a
            // Map/Set with `weak: true`, so `weakMap instanceof Map` is false).
            "Map" => return Ok(matches!(kind, Some(JsObj::Map { weak: false, .. }))),
            "WeakMap" => return Ok(matches!(kind, Some(JsObj::Map { weak: true, .. }))),
            "Set" => return Ok(matches!(kind, Some(JsObj::Set { weak: false, .. }))),
            "WeakSet" => return Ok(matches!(kind, Some(JsObj::Set { weak: true, .. }))),
            "Promise" => return Ok(matches!(kind, Some(JsObj::Promise { .. }))),
            // A RegExp is its own heap variant too, not a prototype-linked object.
            "RegExp" => return Ok(matches!(kind, Some(JsObj::RegExp(_)))),
            "Object" => {
                // Everything object-typed except a null-prototype object is an
                // Object instance.
                let is_obj = matches!(
                    kind,
                    Some(JsObj::Object(_))
                        | Some(JsObj::Array(_))
                        // A namespace object and a builtin function are both
                        // `instanceof Object`: `Math instanceof Object` is true.
                        | Some(JsObj::Builtin(_))
                        | Some(JsObj::Func(_))
                        | Some(JsObj::Class(_))
                        | Some(JsObj::Map { .. })
                        | Some(JsObj::Set { .. })
                        | Some(JsObj::Promise { .. })
                        | Some(JsObj::Generator { .. })
                        | Some(JsObj::RegExp(_))
                );
                if is_obj {
                    // A null-prototype object (Object.create(null) or
                    // setPrototypeOf(o, null)) is NOT an Object instance.
                    if with_host(|h| h.has_null_proto(obj)) {
                        return Ok(false);
                    }
                    return Ok(true);
                }
                return Ok(false);
            }
            // A Node `Buffer` IS a `Uint8Array` subclass instance.
            "Uint8Array" if crate::stdlib::native_tag(obj).as_deref() == Some("Buffer") => {
                return Ok(true);
            }
            // Every typed array carries the same `TypedArray` tag; the constructor
            // it is an instance of is its ELEMENT KIND.
            k if crate::stdlib::native_tag(obj).as_deref() == Some("TypedArray") => {
                return Ok(crate::stdlib::typedarray::kind_of(obj) == k);
            }
            // A native-tagged instance (`WeakRef`, `FinalizationRegistry`,
            // `TextEncoder`, …) is an instance of the builtin whose name matches
            // its hidden `@@native` tag.
            // A singleton kept as a namespace is the one instance of its class
            // (`performance` is also an `EventTarget`).
            c if matches!(&kind, Some(JsObj::Builtin(n))
                if crate::stdlib::singleton_class(n) == Some(c)
                    || (n == "performance" && c == "EventTarget")) =>
            {
                return Ok(true);
            }
            other => {
                if crate::stdlib::native_tag(obj).as_deref() == Some(other) {
                    return Ok(true);
                }
            }
        }
    }
    with_host(|h| h.ensure_error_protos());
    // The native exotic prototypes are built lazily; `instanceof` may be the
    // first thing to ask for them, so materialise them before the chain walk.
    with_host(|h| h.ensure_native_protos());
    let target = match with_host(|h| ctor_prototype(h, ctor)) {
        Some(p) => p,
        None => {
            // 7.3.21 step 5: `C.prototype` that is not an object is a
            // TypeError. A function with no `[[Construct]]` (an arrow, a
            // method, an async function) has no `prototype` at all.
            let no_ctor = with_host(|h| match h.get(ctor) {
                Some(JsObj::Func(fv)) => {
                    fv.is_arrow
                        || h.funcs
                            .get(fv.def_id)
                            .is_some_and(|d| d.is_async || d.is_method)
                }
                _ => false,
            });
            if no_ctor {
                return Err(type_error(
                    "Function has non-object prototype 'undefined' in instanceof check",
                ));
            }
            return Ok(false);
        }
    };
    let mut cur = with_host(|h| h.proto_of(obj));
    while let Some(p) = cur {
        if with_host(|h| h.strict_eq(&p, &target)) {
            return Ok(true);
        }
        cur = with_host(|h| h.proto_of(&p));
    }
    Ok(false)
}

// ── generators (stackful coroutines, same-thread via corosensei) ─────────────

impl JsHost {
    /// Swap the volatile execution context in one shot, returning the previous
    /// one — installs a generator's context on resume, pulls it back on suspend.
    fn install_gen_ctx(&mut self, mut c: GenContext) -> GenContext {
        self.settle_op_pos();
        std::mem::swap(&mut self.frames, &mut c.frames);
        std::mem::swap(&mut self.error, &mut c.error);
        std::mem::swap(&mut self.exc, &mut c.exc);
        std::mem::swap(&mut self.signal, &mut c.signal);
        c
    }
    pub fn is_generator_val(&self, v: &Value) -> bool {
        matches!(self.get(v), Some(JsObj::Generator { .. }))
    }
    /// Whether `v` is an ASYNC generator object — the borrow-free form of
    /// [`is_async_generator`], usable from code already holding the host.
    pub fn is_async_gen_val(&self, v: &Value) -> bool {
        match self.get(v) {
            Some(JsObj::Generator { id }) => self
                .generators
                .get(*id as usize)
                .map(|g| g.async_gen)
                .unwrap_or(false),
            _ => false,
        }
    }
    pub fn gen_done(&self, id: u32) -> bool {
        self.generators
            .get(id as usize)
            .map(|g| g.done)
            .unwrap_or(true)
    }
    fn gen_started(&self, id: u32) -> bool {
        self.generators
            .get(id as usize)
            .map(|g| g.started)
            .unwrap_or(false)
    }
}

/// Build a suspended generator whose body is `chunk`, run in a frame with the
/// already-bound `env`. Nothing executes until the first `gen_resume`. The
/// frame's home class/object and arrow-ness come from the function value `fv`.
fn make_generator(
    chunk: Chunk,
    env: Env,
    this_val: Option<Value>,
    fv: &FuncVal,
    strict: bool,
    owner: Option<String>,
) -> Value {
    let frame = Frame {
        base_env: env.clone(),
        env,
        this_obj: this_val,
        new_target: None,
        home_class: fv.home_class.clone(),
        home_static: fv.home_static,
        home_object: fv.home_object.clone(),
        strict,
        line: 0,
        pos: 0,
        arrow: fv.is_arrow,
        owner,
        is_module: false,
        this_state: ThisState::Plain,
    };
    let id = with_host(|h| {
        let id = h.generators.len() as u32;
        h.generators.push(GenCell {
            coro: None,
            yielder: std::ptr::null(),
            ctx: GenContext {
                frames: vec![frame],
                ..GenContext::default()
            },
            done: false,
            started: false,
            inject: None,
            async_gen: false,
            queue: std::collections::VecDeque::new(),
            running: false,
            stack_floor: 0,
        });
        id
    });
    let body = move |yielder: &corosensei::Yielder<Value, Value>, _first: Value| {
        ensure_coroutine_floor();
        // Same thread → publish the yielder so `yield` (deep in the body's VM)
        // can reach it. Valid for the whole body lifetime.
        with_host(|h| h.generators[id as usize].yielder = yielder as *const _ as *const ());
        let r = run_chunk_on(chunk);
        // A `return` inside the body leaves a Return signal carrying the final
        // value; capture it so `.next()` reports it as the completion value.
        let ret = with_host(|h| match h.signal.take() {
            Some(Signal::Return(v)) => v,
            _ => Value::Undef,
        });
        r.map(|_| ret)
    };
    // The body's stack is allocated here rather than left to `Coroutine::new` so
    // that its size is ours to choose and, above all, so its `limit()` is known:
    // that address is what `stack_exhausted` must compare against while the body
    // runs, since a coroutine does NOT run on the thread stack pthread reports.
    // A refused reservation still yields a working generator on corosensei's own
    // 1 MiB default, with a floor derived on entry instead.
    let (coro, floor) = match corosensei::stack::DefaultStack::new(CORO_STACK_SIZE) {
        Ok(stack) => {
            let floor = coro_stack_floor(&stack);
            (corosensei::Coroutine::with_stack(stack, body), floor)
        }
        Err(_) => (corosensei::Coroutine::new(body), 0),
    };
    with_host(|h| {
        h.generators[id as usize].coro = Some(coro);
        h.generators[id as usize].stack_floor = floor;
    });
    with_host(|h| h.alloc(JsObj::Generator { id }))
}

/// `yield v` — suspend the running generator, handing `v` to the resumer; returns
/// the value the next `gen_resume(x)` supplies (a `.next(x)` argument).
pub fn gen_yield(v: Value) -> Result<Value, String> {
    let id = match CUR_GEN.with(|c| c.get()) {
        Some(id) => id,
        None => return Err(type_error("yield outside a generator")),
    };
    let yp = with_host(|h| h.generators[id as usize].yielder);
    // SAFETY: same-thread coroutine; the yielder lives for the whole body, and we
    // only reach here from inside that body (its stack is live).
    let yielder = unsafe { &*(yp as *const corosensei::Yielder<Value, Value>) };
    let sent = yielder.suspend(v);
    // On resume, a `.return(v)`/`.throw(e)` may have queued a forced completion:
    // convert it into a Return signal / thrown value so the body unwinds and any
    // `finally` runs, exactly as a source-level `return`/`throw` would.
    if let Some(inj) = with_host(|h| h.generators[id as usize].inject.take()) {
        match inj {
            GenInject::Return(rv) => {
                with_host(|h| h.signal = Some(Signal::Return(rv)));
                return Ok(Value::Undef);
            }
            GenInject::Throw(ev) => {
                let msg = with_host(|h| crate::builtins::error_string(h, &ev));
                with_host(|h| h.exc = Some(ev));
                return Err(msg);
            }
        }
    }
    Ok(sent)
}

/// `generator.return(v)`: force the generator to complete, running any pending
/// `finally`. If it is already done (or never started) it just reports
/// `{value:v, done:true}` without executing the body.
pub fn gen_return(gen: &Value, v: Value) -> Result<GenStep, String> {
    let id = match with_host(|h| h.get(gen).cloned()) {
        Some(JsObj::Generator { id }) => id,
        _ => return Err(type_error("not a generator")),
    };
    // Not started yet (coro present, ctx never resumed) OR already done → no body
    // to unwind: complete immediately with the supplied value.
    let started = with_host(|h| h.gen_started(id));
    if with_host(|h| h.generators[id as usize].done) || !started {
        with_host(|h| h.generators[id as usize].done = true);
        return Ok(GenStep::Done(v));
    }
    with_host(|h| h.generators[id as usize].inject = Some(GenInject::Return(v)));
    gen_resume(gen, Value::Undef)
}

/// `generator.throw(e)`: inject a throw at the suspension point, running any
/// pending `finally` and letting an enclosing `try/catch` in the body handle it.
pub fn gen_throw(gen: &Value, e: Value) -> Result<GenStep, String> {
    let id = match with_host(|h| h.get(gen).cloned()) {
        Some(JsObj::Generator { id }) => id,
        _ => return Err(type_error("not a generator")),
    };
    let started = with_host(|h| h.gen_started(id));
    if with_host(|h| h.generators[id as usize].done) || !started {
        // A throw into a done/unstarted generator propagates to the caller.
        with_host(|h| h.generators[id as usize].done = true);
        let msg = with_host(|h| crate::builtins::error_string(h, &e));
        with_host(|h| h.exc = Some(e));
        return Err(msg);
    }
    with_host(|h| h.generators[id as usize].inject = Some(GenInject::Throw(e)));
    gen_resume(gen, Value::Undef)
}

/// Outcome of resuming a generator: a yielded value (not done), or the final
/// completion value (done).
pub enum GenStep {
    Yield(Value),
    Done(Value),
}

/// Resume a generator until its next `yield` or its body returns. Preserves the
/// shared host: the coroutine is taken out so the body re-enters `with_host`
/// freely, and the volatile context is swapped so the caller's frames/signal
/// survive the switch.
pub fn gen_resume(gen: &Value, send: Value) -> Result<GenStep, String> {
    let id = match with_host(|h| h.get(gen).cloned()) {
        Some(JsObj::Generator { id }) => id,
        _ => return Err(type_error("not a generator")),
    };
    if with_host(|h| h.generators[id as usize].done) {
        return Ok(GenStep::Done(Value::Undef));
    }
    let mut coro = match with_host(|h| h.generators[id as usize].coro.take()) {
        Some(c) => c,
        None => return Err("TypeError: generator already executing".into()),
    };
    with_host(|h| h.generators[id as usize].started = true);
    let gen_ctx = with_host(|h| std::mem::take(&mut h.generators[id as usize].ctx));
    let mut caller_ctx = with_host(|h| {
        let mut caller = h.install_gen_ctx(gen_ctx);
        h.outer_frames.push(std::mem::take(&mut caller.frames));
        caller
    });
    let prev = CUR_GEN.with(|c| c.replace(Some(id)));
    // The body runs on the coroutine's OWN stack, so the guard's floor has to
    // move with it and move back on suspend — generators nest, and a resume from
    // inside another generator must restore that one's floor, not the thread's.
    let coro_floor = with_host(|h| h.generators[id as usize].stack_floor);
    let caller_floor = swap_stack_floor(coro_floor);

    let out = coro.resume(send); // no host borrow held; body drives its own VM

    let measured = swap_stack_floor(caller_floor);
    // A coroutine on corosensei's default stack has no known bounds, so the
    // floor it measured for itself on first entry is kept for later resumes.
    if coro_floor == 0 && measured != 0 {
        with_host(|h| h.generators[id as usize].stack_floor = measured);
    }
    CUR_GEN.with(|c| c.set(prev));
    let mut gen_ctx = with_host(|h| {
        caller_ctx.frames = h.outer_frames.pop().unwrap_or_default();
        h.install_gen_ctx(caller_ctx)
    });
    // A `throw` inside the body left the thrown VALUE in the generator's context,
    // which the swap above just stashed away. Hand it to the caller so the
    // rejection/catch keeps the original error object instead of a string rebuild.
    let thrown = gen_ctx.exc.take();
    with_host(|h| {
        if let Some(v) = thrown {
            h.exc = Some(v);
        }
        h.generators[id as usize].ctx = gen_ctx;
        h.generators[id as usize].coro = Some(coro);
    });

    match out {
        corosensei::CoroutineResult::Yield(y) => Ok(GenStep::Yield(y)),
        corosensei::CoroutineResult::Return(r) => {
            // Release the coroutine — and with it the mmap'd stack it owns —
            // the moment the body completes. `h.generators` only ever grows (an
            // id is never reused), so a program that awaits in a loop otherwise
            // accumulates one whole [`CORO_STACK_SIZE`] reservation per call for
            // the life of the process. A finished generator is never resumed:
            // `gen_resume` returns `Done` on the `done` flag before it looks.
            with_host(|h| {
                let g = &mut h.generators[id as usize];
                g.done = true;
                g.coro = None;
            });
            match r {
                Ok(v) => Ok(GenStep::Done(v)),
                Err(e) => Err(e),
            }
        }
    }
}

/// Force a generator to completion (used by `.return()` and abandoned loops):
/// marks it done without running further.
pub fn gen_close(gen: &Value) {
    if let Some(JsObj::Generator { id }) = with_host(|h| h.get(gen).cloned()) {
        with_host(|h| h.generators[id as usize].done = true);
    }
}

// ── iteration protocol (arrays, strings, Map/Set, generators, Symbol.iterator) ─

/// Convert a Map/Set key value into a `MapKey` under SameValueZero.
pub fn map_key(h: &JsHost, v: &Value) -> MapKey {
    match v {
        Value::Undef => MapKey::Undef,
        Value::Bool(b) => MapKey::Bool(*b),
        Value::Int(n) => MapKey::Num(norm_num_bits(*n as f64)),
        Value::Float(f) => MapKey::Num(norm_num_bits(*f)),
        Value::Str(s) => MapKey::Str((**s).clone()),
        Value::Obj(i) => match h.get(v) {
            Some(JsObj::Str(s)) => MapKey::Str(s.clone()),
            Some(JsObj::Null) => MapKey::Null,
            Some(JsObj::BigInt(b)) => MapKey::Big(b.to_string()),
            Some(JsObj::Builtin(n)) => MapKey::Intrinsic(builtin_identity(n).to_string()),
            _ => MapKey::Ref(*i),
        },
        _ => MapKey::Undef,
    }
}

/// Canonical bit pattern for a Map/Set numeric key: `NaN` → one value, `-0` → `+0`.
fn norm_num_bits(f: f64) -> u64 {
    if f.is_nan() {
        return f64::NAN.to_bits();
    }
    if f == 0.0 {
        return 0.0f64.to_bits(); // fold -0 into +0
    }
    f.to_bits()
}

/// Fully materialize any iterable into a vector of values.
/// Pull at most `n` values, then close the iterator — 8.6.2
/// IteratorBindingInitialization, which is what an array destructuring pattern
/// without a `...rest` element performs.
///
/// The distinction from [`iter_all`] is not an optimization. A pattern names a
/// fixed number of targets, so the spec pulls exactly that many and calls
/// IteratorClose on whatever is left; draining instead made
///
/// ```text
/// const [first] = infiniteGenerator();
/// ```
///
/// run forever. It is also observable on any finite iterator, as the count of
/// `next()` calls and whether `return()` ever ran.
///
/// A `...rest` element genuinely consumes the remainder, so those patterns keep
/// using `iter_all` and an unbounded source hangs there in node too.
pub fn iter_take(v: &Value, n: usize) -> Result<Vec<Value>, String> {
    // A Proxy's iterator comes from its traps and is stepped like any other:
    // only `n` steps run, so `const [a, b] = proxy` reads `length` three times
    // rather than once per element.
    if let Some(iterator) = crate::proxy::get_iterator(v)? {
        if with_host(|h| matches!(h.get(&iterator), Some(JsObj::Iter { .. }))) {
            let mut out = Vec::new();
            while out.len() < n {
                match crate::builtins::iter_step(&iterator).transpose()?.flatten() {
                    Some(x) => out.push(x),
                    None => break,
                }
            }
            return Ok(out);
        }
        return take_from_iterator(&iterator, n);
    }
    if with_host(|h| h.is_generator_val(v)) {
        let mut out = Vec::new();
        while out.len() < n {
            match gen_resume(v, Value::Undef)? {
                GenStep::Yield(x) => out.push(x),
                _ => return Ok(out), // ran out on its own; nothing left to close
            }
        }
        // Stopped early: `.return()` resumes it at the yield so `finally` runs,
        // and a throw from that `finally` is the destructuring's (7.4.11 with a
        // normal completion).
        gen_return(v, Value::Undef)?;
        return Ok(out);
    }
    if let Some(iter_fn) = user_iterator_fn(v) {
        let iterator = call_iterator_method(&iter_fn, v)?;
        return take_from_iterator(&iterator, n);
    }
    // Arrays, strings, Map/Set: already materialized, and their built-in
    // iterators carry no `return`, so there is nothing to close. The same
    // reachability rule as `iter_all` applies — this is the DESTRUCTURING
    // entry point, and `const [x] = a` bound 1 from an array whose prototype no
    // longer carried `Symbol.iterator`.
    if !crate::builtins::own_intrinsic_reachable_pub(v) {
        let shown = with_host(|h| h.inspect(v));
        return Err(type_error(&format!("{shown} is not iterable")));
    }
    with_host(|h| h.iter_vec(v)).map(|items| items.into_iter().take(n).collect())
}

/// Up to `n` steps of a protocol iterator object, then IteratorClose if it did
/// not run out on its own.
fn take_from_iterator(iterator: &Value, n: usize) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    while out.len() < n {
        match iterator_step_value(iterator)? {
            Some(v) => out.push(v),
            None => return Ok(out),
        }
    }
    // IteratorClose (7.4.11) for a NORMAL completion: `return` is optional on
    // the protocol, but when present its throw propagates and its result must
    // be an object.
    if let Ok(ret) = get_prop_chain(iterator, "return") {
        if with_host(|h| is_callable(h, &ret)) {
            let result = invoke(&ret, Vec::new(), Some(iterator.clone()))?;
            require_iter_result(&result)?;
        }
    }
    Ok(out)
}

/// `GetIteratorFromMethod` (7.4.3): call `@@iterator` on `src` and refuse a
/// result that is not an object, with V8's wording, before anything reads
/// `next` off it.
pub fn call_iterator_method(iter_fn: &Value, src: &Value) -> Result<Value, String> {
    let iterator = invoke(iter_fn, Vec::new(), Some(src.clone()))?;
    if with_host(|h| is_primitive(h, &iterator) || h.is_nullish(&iterator)) {
        return Err(type_error(
            "Result of the Symbol.iterator method is not an object",
        ));
    }
    Ok(iterator)
}

/// [`iter_all`] for a BUILTIN consuming an iterable argument (`new Set(x)`,
/// `Object.fromEntries(x)`, `Promise.all(x)`): V8 has no source text to name
/// there, so a non-iterable is reported by type —
/// `number 5 is not iterable (cannot read property Symbol(Symbol.iterator))`.
pub fn iter_all_for_builtin(v: &Value) -> Result<Vec<Value>, String> {
    iter_all(v).map_err(|e| {
        let shown = with_host(|h| h.inspect(v));
        if e == type_error(&format!("{shown} is not iterable")) {
            type_error(&crate::builtins::not_iterable_typed(v))
        } else {
            e
        }
    })
}

pub fn iter_all(v: &Value) -> Result<Vec<Value>, String> {
    // A Proxy iterates through its traps (see `crate::proxy::iterate`); it has
    // no heap variant `iter_vec` could recognise.
    if let Some(items) = crate::proxy::iterate(v)? {
        return Ok(items);
    }
    // Generators / user iterators must resume without a live host borrow.
    if with_host(|h| h.is_generator_val(v)) {
        let mut out = Vec::new();
        while let GenStep::Yield(x) = gen_resume(v, Value::Undef)? {
            out.push(x);
        }
        return Ok(out);
    }
    // A live array iterator is stepped to the end, so an accessor or a hole
    // reads as `a[i]` does and the iterator is left exhausted, as spreading it
    // leaves it in node.
    if with_host(|h| matches!(h.get(v), Some(JsObj::Iter { array: Some(_), .. }))) {
        let mut out = Vec::new();
        while let Some(x) = crate::builtins::iter_step(v).transpose()?.flatten() {
            out.push(x);
        }
        return Ok(out);
    }
    // Object with a user-defined Symbol.iterator: drive its iterator protocol.
    // Checked BEFORE the reachability guard below, since an own `Symbol
    // .iterator` makes a value iterable no matter what its prototype is.
    if let Some(iter_fn) = user_iterator_fn(v) {
        let iterator = call_iterator_method(&iter_fn, v)?;
        return drain_iterator(&iterator);
    }
    // The fast paths below read a builtin's backing storage directly, which is
    // only legitimate while that builtin's `Symbol.iterator` is still
    // reachable: replacing the prototype takes it away, and node then reports
    // the value as not iterable. Spread, destructuring and `Array.from`'s
    // iterable branch all funnel through here.
    if !crate::builtins::own_intrinsic_reachable_pub(v) {
        let shown = with_host(|h| h.inspect(v));
        return Err(type_error(&format!("{shown} is not iterable")));
    }
    // A String wrapper iterates its code POINTS, exactly as the primitive does
    // (22.1.3.34) — `[...new String("ab")]` is `["a","b"]`, not a TypeError.
    if let Some(prim) = crate::builtins::wrapped_primitive(v) {
        if with_host(|h| matches!(h.get(&prim), Some(JsObj::Str(_)))) {
            return iter_all(&prim);
        }
    }
    // An array's index ACCESSORS are not in its backing vector, so iterating one
    // (spread, `for-of`, `Array.from`) has to resolve them the way the
    // `Array.prototype` methods do.
    let mut items = with_host(|h| h.iter_vec(v))?;
    if with_host(|h| matches!(h.get(v), Some(JsObj::Array(_)))) {
        crate::builtins::resolve_index_accessors_pub(v, &mut items);
    }
    Ok(items)
}

// ── async iteration (`for await (… of …)`) ───────────────────────────────────

/// Obtain an async iterator for `for await`. If `src` has a `Symbol.asyncIterator`
/// method, use it (its `.next()` returns a promise of `{value, done}`); otherwise
/// fall back to the sync iterable, materialized into a `JsObj::Iter` whose values
/// are awaited one at a time by `async_step`.
pub fn get_async_iterator(src: &Value) -> Result<Value, String> {
    if let Some(f) = user_async_iterator_fn(src) {
        let iterator = invoke(&f, Vec::new(), Some(src.clone()))?;
        if with_host(|h| is_primitive(h, &iterator) || h.is_nullish(&iterator)) {
            return Err(type_error(
                "Result of the Symbol.asyncIterator method is not an object",
            ));
        }
        return Ok(iterator);
    }
    // An `async function*` object IS its own async iterator; draining it into a
    // list here would run the whole body (and any `finally`) before the consumer
    // sees the first value.
    if let Some(JsObj::Generator { id }) = with_host(|h| h.get(src).cloned()) {
        if with_host(|h| h.generators[id as usize].async_gen) {
            return Ok(src.clone());
        }
    }
    let items = iter_all(src)?;
    Ok(with_host(|h| {
        h.alloc(JsObj::Iter {
            items,
            idx: 0,
            array: None,
            brand: None,
        })
    }))
}

/// If `v` has an own/inherited `Symbol.asyncIterator` method, return it.
fn user_async_iterator_fn(v: &Value) -> Option<Value> {
    // A PROXY supplies the protocol through its `get` trap and is not a plain
    // object, so the shape test below rejects it outright.
    if with_host(|h| h.kind_of(v)) == Some(ObjKind::Proxy) {
        return protocol_lookup(v, "@@asyncIterator")
            .ok()
            .flatten()
            .filter(|f| with_host(|h| is_callable(h, f)));
    }
    let is_plain = with_host(|h| matches!(h.get(v), Some(JsObj::Object(_))));
    if !is_plain {
        return None;
    }
    // Full property resolution, not a stored-property lookup — the same reason
    // `user_iterator_fn` does it for the SYNC protocol. A NATIVE-tagged object
    // dispatches its methods through the stdlib method table rather than a
    // property map, so `lookup_chain` reported no `Symbol.asyncIterator` for one
    // even though reading it gives a function: `for await (const v of
    // timersPromises.setInterval(…))` said the iterator "is not iterable".
    let f = crate::builtins::get_property(v, "@@asyncIterator").ok()?;
    with_host(|h| is_callable(h, &f)).then_some(f)
}

/// One step of a `for await` loop: return a Promise that settles to a
/// `{value, done}` record. For a native async iterator this is `iter.next()`
/// (already a promise of the record). For the sync fallback it pops the next raw
/// value, awaits it, and packages `{value: resolved, done:false}` (or
/// `{done:true}` at exhaustion).
pub fn async_step(iterator: &Value) -> Result<Value, String> {
    // An `async function*` object: resume it through the await-aware driver.
    if let Some(JsObj::Generator { id }) = with_host(|h| h.get(iterator).cloned()) {
        if with_host(|h| h.generators[id as usize].async_gen) {
            return Ok(async_gen_step(iterator, Value::Undef));
        }
    }
    // Sync-fallback iterator: drive it here, awaiting each yielded value.
    if let Some(JsObj::Iter { items, idx, .. }) = with_host(|h| h.get(iterator).cloned()) {
        if idx >= items.len() {
            // `AsyncFromSyncIteratorContinuation` resolves the record THROUGH a
            // promise even at exhaustion, so the `done: true` step costs the same
            // two microtask ticks a value step does.
            let step = with_host(|h| h.new_promise());
            let sid = with_host(|h| h.promise_id(&step).unwrap());
            with_host(|h| {
                h.queue_micro_native(Box::new(move || {
                    resolve_promise_val(sid, iter_record(Value::Undef, true));
                    Ok(())
                }))
            });
            return Ok(step);
        }
        let raw = items[idx].clone();
        with_host(|h| {
            if let Some(JsObj::Iter { idx, .. }) = h.get_mut(iterator) {
                *idx += 1;
            }
        });
        // Await the raw value (adopts a promise's resolution), then wrap.
        let step = with_host(|h| h.new_promise());
        let sid = with_host(|h| h.promise_id(&step).unwrap());
        let raw_p = promise_of(&raw);
        let raw_id = with_host(|h| h.promise_id(&raw_p).unwrap());
        subscribe_native(
            raw_id,
            Box::new(move |state, val| {
                if state == PromiseState::Rejected {
                    reject_promise_val(sid, val);
                } else {
                    resolve_promise_val(sid, iter_record(val, false));
                }
                Ok(())
            }),
        );
        return Ok(step);
    }
    // Native async iterator: `iter.next()` returns the {value,done} promise.
    // Whether what it settles to is an object is checked after the `await`
    // (`ITER_RESULT`), which adds no microtask turn of its own.
    let r = call_method(iterator, "next", Vec::new())?;
    Ok(promise_of(&r))
}

/// If `v` has an own/inherited `Symbol.iterator` method (internal key
/// `@@iterator`), return it. Arrays/strings use the native fast path instead.
pub fn user_iterator_fn(v: &Value) -> Option<Value> {
    let is_plain = with_host(|h| matches!(h.get(v), Some(JsObj::Object(_))));
    if !is_plain {
        return None;
    }
    // Full property resolution, not a stored-property lookup: a NATIVE-tagged
    // object (`URLSearchParams`, `Headers`) dispatches its methods through the
    // stdlib method table rather than a property map, so `lookup_chain` reported
    // no `Symbol.iterator` for one even though reading it gave a function —
    // `[...new URLSearchParams('a=1')]` threw `{} is not iterable`.
    let f = crate::builtins::get_property(v, "@@iterator").ok()?;
    with_host(|h| is_callable(h, &f)).then_some(f)
}

/// [`iter_for_each`] for a BUILTIN consuming an iterable argument, with the
/// type-named not-iterable wording of [`iter_all_for_builtin`].
pub fn iter_for_each_for_builtin(
    src: &Value,
    mut f: impl FnMut(Value, usize) -> Result<(), String>,
) -> Result<(), String> {
    // Mapped only when the failure came before any element was visited, so a
    // callback's own error is never reworded. Nothing is probed up front: that
    // would consume a generator.
    let mut visited = false;
    let r = iter_for_each(src, |v, i| {
        visited = true;
        f(v, i)
    });
    match r {
        Err(e) if !visited => {
            let shown = with_host(|h| h.inspect(src));
            if e == type_error(&format!("{shown} is not iterable")) {
                Err(type_error(&crate::builtins::not_iterable_typed(src)))
            } else {
                Err(e)
            }
        }
        r => r,
    }
}

/// Drive an iterator object (one with a `.next()` returning `{value, done}`) to
/// exhaustion.
/// Step `src`'s iterator, handing each value to `f`, and CLOSE the iterator if
/// `f` exits abruptly (7.4.9 IteratorClose).
///
/// The difference from `iter_all` + a loop is that this never materializes the
/// whole sequence: `Array.from(infinite, mapFn)` where `mapFn` throws has to
/// stop at the first call, and draining first means it never gets there at all.
pub fn iter_for_each(
    src: &Value,
    mut f: impl FnMut(Value, usize) -> Result<(), String>,
) -> Result<(), String> {
    // Only a USER iterator can be infinite or observe its own close; every
    // other shape is already a finite materialized sequence.
    let Some(iter_fn) = user_iterator_fn(src) else {
        for (i, v) in iter_all(src)?.into_iter().enumerate() {
            f(v, i)?;
        }
        return Ok(());
    };
    let iterator = call_iterator_method(&iter_fn, src)?;
    let mut i = 0usize;
    loop {
        let Some(value) = iterator_step_value(&iterator)? else {
            return Ok(());
        };
        if let Err(e) = f(value, i) {
            // The callback's error wins over anything `return()` raises, so a
            // throwing `return` is swallowed here (7.4.9 step 6).
            let _ = close_iterator(&iterator);
            return Err(e);
        }
        i += 1;
    }
}

/// Call `iterator.return()` if it has one, as IteratorClose does.
pub fn close_iterator(iterator: &Value) -> Result<(), String> {
    let has = crate::builtins::get_property(iterator, "return")?;
    if with_host(|h| is_callable(h, &has)) {
        call_method(iterator, "return", Vec::new())?;
    }
    Ok(())
}

pub(crate) fn drain_iterator(iterator: &Value) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    while let Some(v) = iterator_step_value(iterator)? {
        out.push(v);
    }
    Ok(out)
}

/// `IteratorStepValue` (7.4.8): call `next`, refuse a result that is not an
/// object, then read `done` and — unless done — `value`. Without the object
/// check a `next` returning a primitive read `done` as `undefined` forever, so
/// the loop never ended.
pub fn iterator_step_value(iterator: &Value) -> Result<Option<Value>, String> {
    // `GetIteratorFromMethod` reads `next` once and every step CALLS that
    // value, so a missing one is `undefined is not a function`, not a method
    // lookup failure on the iterator.
    let next = get_prop_chain(iterator, "next")?;
    if !with_host(|h| is_callable(h, &next)) {
        return Err(type_error(&not_a_function_message(&next)));
    }
    let result = call_method(iterator, "next", Vec::new())?;
    require_iter_result(&result)?;
    // Read first: resolving the property re-enters the host, so doing it
    // inside the `with_host` closure double-borrows and aborts.
    let done = get_prop_chain(&result, "done")?;
    if with_host(|h| h.truthy(&done)) {
        return Ok(None);
    }
    get_prop_chain(&result, "value").map(Some)
}

/// 7.4.4 `IteratorNext` step 3: an iterator result must be an object.
pub fn require_iter_result(result: &Value) -> Result<(), String> {
    let object = with_host(|h| {
        matches!(result, Value::Obj(_)) && !h.is_null(result) && !is_primitive(h, result)
    });
    if object {
        return Ok(());
    }
    Err(type_error(&format!(
        "Iterator result {} is not an object",
        crate::builtins::no_side_effects_string_pub(result)
    )))
}

/// Property read that walks the prototype chain (used by iteration helpers).
/// Whether the builtin named `n` is CALLABLE. Most are (`Array`, `parseInt`,
/// `Math.floor`); the exceptions are the namespace objects a script can only
/// read properties off (`Math`, `JSON`, every `require()`d core module), which
/// report `typeof === "object"` and carry no `name`/`length`.
pub fn builtin_is_callable(n: &str) -> bool {
    // A `<Ctor>.prototype` handle is a namespace of methods, not a function:
    // `typeof Set.prototype` is `"object"`, and treating it as callable made it
    // brand `[object Function]`, inspect as `[Function: prototype]`, and answer
    // `true` to `instanceof Function`. `Function.prototype` is the one that
    // really IS callable (10.2.4: it is an anonymous built-in that returns
    // undefined), which is why it is not stripped here.
    if n != "Function.prototype" && n.ends_with(".prototype") {
        return false;
    }
    // A `match` rather than a slice scan: this runs on every callability test,
    // which is every call and every `ToPrimitive`, and a `contains` over the
    // list below compares against all 56 entries before answering "callable" —
    // the common case. The compiler turns the arms into a length-then-bytes
    // decision tree instead.
    !matches!(
        n,
        "Math"
            | "JSON"
            | "console"
            | "Reflect"
            | "process"
            | "Atomics"
            | "performance"
            | "fs"
            | "path"
            | "os"
            | "util"
            | "util/types"
            | "crypto"
            | "webcrypto"
            | "SubtleCrypto"
            | "querystring"
            | "events"
            | "timers"
            | "perf_hooks"
            | "async_hooks"
            | "diagnostics_channel"
            | "v8"
            | "dns"
            | "punycode"
            | "child_process"
            | "tty"
            | "url"
            | "zlib"
            | "string_decoder"
            | "http"
            | "net"
            | "buffer"
            | "function"
            | "path/win32"
            | "fs/promises"
            | "stream/web"
            | "timers/promises"
            | "dns/promises"
            | "https"
            | "http2"
            | "tls"
            | "dgram"
            | "cluster"
            | "worker_threads"
            | "readline"
            | "readline/promises"
            | "repl"
            | "vm"
            | "domain"
            | "trace_events"
            | "wasi"
            | "inspector"
            | "object"
    )
        // The live `require.cache` view is a plain object to a script, not
        // something it can call.
        && n != crate::builtins::REQUIRE_CACHE
}

pub fn get_prop_chain(recv: &Value, name: &str) -> Result<Value, String> {
    crate::builtins::get_property(recv, name)
}

/// Whether `v` is an ECMAScript primitive, i.e. `ToPrimitive` is the identity
/// on it. `undefined`, `null`, booleans, numbers, strings, symbols and bigints
/// qualify; every other heap cell (objects, arrays, functions, `Map`/`Set`,
/// native-tagged instances) is an object and must be converted.
pub fn is_primitive(h: &JsHost, v: &Value) -> bool {
    match v {
        Value::Obj(_) => matches!(
            h.get(v),
            None | Some(JsObj::Null)
                | Some(JsObj::Str(_))
                | Some(JsObj::Symbol { .. })
                | Some(JsObj::BigInt(_))
        ),
        _ => true,
    }
}

/// `ToPrimitive(v, hint)` — ECMA-262 7.1.1. `hint` is `"default"`, `"number"`
/// or `"string"`.
///
/// An object carrying a `Symbol.toPrimitive` method (internal key
/// `@@toPrimitive`) has it called with the hint and must return a primitive.
/// Otherwise `OrdinaryToPrimitive` (7.1.1.1) tries `valueOf` then `toString` —
/// the order reversed for the string hint — and takes the FIRST call whose
/// result is a primitive. An object that yields no primitive (a null-prototype
/// object has neither method) throws V8's
/// `TypeError: Cannot convert object to primitive value`.
///
/// This is the conversion behind `+`, `-`/`*`/`/`/`%`/`**`, the relational
/// operators, `==` against a primitive, and `ToPropertyKey` — all of which used
/// to read `str_of` directly and so never invoked a user `valueOf`.
pub fn to_primitive(v: &Value, hint: &str) -> Result<Value, String> {
    if with_host(|h| is_primitive(h, v)) {
        return Ok(v.clone());
    }
    if let Some(f) = protocol_lookup(v, "@@toPrimitive")? {
        if with_host(|h| is_callable(h, &f)) {
            let hv = with_host(|h| h.new_str(hint.to_string()));
            let r = invoke(&f, vec![hv], Some(v.clone()))?;
            if with_host(|h| is_primitive(h, &r)) {
                return Ok(r);
            }
            return Err(type_error("Cannot convert object to primitive value"));
        }
        // 7.3.11 GetMethod: a present, non-nullish, non-callable value is a
        // TypeError, worded the way V8 words a bad callee (type, then value).
        if !with_host(|h| h.is_nullish(&f)) {
            return Err(type_error(&format!(
                "{} is not a function",
                describe_non_callable(&f)
            )));
        }
    }
    // `Date.prototype[@@toPrimitive]` (21.4.4.45) treats the DEFAULT hint as
    // `"string"`, which is why `new Date() + 1` concatenates while
    // `new Date() - 1` is arithmetic.
    let hint = if hint == "default" && crate::stdlib::native_tag(v).as_deref() == Some("Date") {
        "string"
    } else {
        hint
    };
    ordinary_to_primitive(v, hint)
}

/// V8's rendering of a non-callable value in an "is not a function" message
/// for a `GetMethod` failure: `number 7`, `string "s"`, `boolean true`, and the
/// bare type name for everything else.
fn describe_non_callable(v: &Value) -> String {
    with_host(|h| {
        let t = h.type_of(v);
        match t {
            "number" | "boolean" => format!("{t} {}", h.str_of(v)),
            "string" => format!("string \"{}\"", h.str_of(v)),
            _ => t.to_string(),
        }
    })
}

/// `OrdinaryToPrimitive(O, hint)` (7.1.1.1): `valueOf` then `toString`, the
/// order reversed for the `"string"` hint, each read with `[[Get]]`; the first
/// call that returns a primitive wins.
pub fn ordinary_to_primitive(v: &Value, hint: &str) -> Result<Value, String> {
    let order = if hint == "string" {
        ["toString", "valueOf"]
    } else {
        ["valueOf", "toString"]
    };
    // Whether either candidate was actually CALLED. The `[object Tag]` fallback
    // below is for exotics whose property funnel exposes no callable
    // `toString`, not for an object whose own methods ran and returned
    // non-primitives — that case is the spec's TypeError, and branding it
    // instead meant `({ valueOf: () => ({}), toString: () => ({}) }) + 1`
    // quietly produced `"[object Object]1"`.
    let mut called_any = false;
    for m in order {
        let f = crate::builtins::get_property(v, m).unwrap_or(Value::Undef);
        if !with_host(|h| is_callable(h, &f)) {
            continue;
        }
        called_any = true;
        // On a Proxy the resolved method is a thunk bound to the TARGET, so
        // invoking it directly would stringify the target — `String(new
        // Proxy(function f(){}, {}))` reported `f`'s source where V8 reports the
        // native-code form. `call_proxy_method` re-dispatches the generic
        // `Function.prototype`/`Object.prototype` methods against the proxy,
        // reusing the method already read here (the `get` trap fires once).
        let r = if with_host(|h| h.kind_of(v)) == Some(ObjKind::Proxy) {
            call_proxy_method(v, m, f, Vec::new())?
        } else {
            invoke(&f, Vec::new(), Some(v.clone()))?
        };
        if with_host(|h| is_primitive(h, &r)) {
            return Ok(r);
        }
    }
    // Every object except a null-prototype one inherits `Object.prototype
    // .toString`, which always returns a string — so the exhausted-methods
    // TypeError is reachable only there. The exotics whose property funnel has
    // no `toString` entry of its own (`Map`, `Set`, `Promise`, …) land here and
    // get the same `[object Tag]` brand V8 gives them.
    // A proxy WITH a `get` trap is not one of those exotics: the trap answered
    // for both method names, and if what came back was not callable there is
    // nothing left to call — `String(new Proxy({}, { get: () => undefined }))`
    // is a TypeError on node, where branding it `[object Object]` invented a
    // conversion the trap explicitly refused. A TRAPLESS proxy is different: its
    // read forwarded to the target, so `String(new Proxy(new Map(), {}))` gets
    // the target's `[object Map]` brand exactly as the bare `Map` does.
    if !called_any && !with_host(|h| h.has_null_proto(v)) && !crate::proxy::has_trap(v, "get") {
        return crate::builtins::proto_method(v, "Object:toString", Vec::new());
    }
    Err(type_error("Cannot convert object to primitive value"))
}

/// `ToString(v)` with `ToPrimitive` method dispatch: an object is converted
/// with the string hint (so a user `toString` — or `valueOf`, if `toString`
/// is absent or returns an object — is invoked), then rendered by `str_of`.
/// Returns a heap string value.
pub fn to_string_value(v: &Value) -> Result<Value, String> {
    let p = to_primitive(v, "string")?;
    // `ToString(symbol)` throws (7.1.17 step 2) — the ONLY conversion a symbol
    // refuses. `String(sym)` is the documented exception and is handled at that
    // call site, not here, so every implicit coercion (`sym + ''`, `` `${sym}` ``,
    // `[sym].join()`) rejects the way node does instead of silently rendering
    // `Symbol(desc)`.
    if with_host(|h| matches!(h.get(&p), Some(JsObj::Symbol { .. }))) {
        return Err(type_error("Cannot convert a Symbol value to a string"));
    }
    Ok(with_host(|h| {
        let s = h.str_of(&p);
        h.new_str(s)
    }))
}

/// `String(v)` — 22.1.1.1. Identical to [`to_string_value`] except that a
/// SYMBOL argument is allowed and renders as `Symbol(desc)` (step 2a).
pub fn string_ctor_value(v: &Value) -> Result<Value, String> {
    if with_host(|h| matches!(h.get(v), Some(JsObj::Symbol { .. }))) {
        return Ok(with_host(|h| {
            let s = h.str_of(v);
            h.new_str(s)
        }));
    }
    to_string_value(v)
}

/// `ToNumber(v)` — ECMA-262 7.1.4 — with the object case going through
/// `ToPrimitive(v, number)` first, so `+{ valueOf() { return 7 } }` is `7` and
/// `+new Date(0)` is `0`. `JsHost::to_number` alone cannot do this: it runs
/// under the host borrow and so can never invoke a JS `valueOf`.
pub fn to_number_value(v: &Value) -> Result<f64, String> {
    // `ToNumber(symbol)` throws (7.1.4 step 2). It is primitive, so without this
    // it fell into `to_number` and quietly produced `NaN` — `Number(Symbol())`
    // and `+Symbol()` are both `TypeError` on node v26.7.0.
    if with_host(|h| matches!(h.get(v), Some(JsObj::Symbol { .. }))) {
        return Err(type_error("Cannot convert a Symbol value to a number"));
    }
    // A BigInt PRIMITIVE is refused here too (7.1.4 step 2 is only about symbols
    // and BigInts together: `ToNumber(1n)` throws). Only the post-`ToPrimitive`
    // check below caught a boxed one.
    if with_host(|h| matches!(h.get(v), Some(JsObj::BigInt(_)))) {
        return Err(type_error("Cannot convert a BigInt value to a number"));
    }
    if let Some(n) = with_host(|h| is_primitive(h, v).then(|| h.to_number(v))) {
        return Ok(n);
    }
    let p = to_primitive(v, "number")?;
    // Steps 2-3 apply to the ToPrimitive RESULT, not only to the argument. Only
    // the argument was checked, so an object whose conversion yields a symbol or
    // a BigInt slipped past: `+Object(9n)` answered 9 and
    // `+{ [Symbol.toPrimitive]() { return Symbol('s') } }` answered NaN, where
    // both are TypeErrors. `Number(x)` is ToNumeric and keeps its own path,
    // which is why `Number(Object(9n))` is still 9.
    match with_host(|h| h.get(&p).cloned()) {
        Some(JsObj::Symbol { .. }) => Err(type_error("Cannot convert a Symbol value to a number")),
        Some(JsObj::BigInt(_)) => Err(type_error("Cannot convert a BigInt value to a number")),
        _ => Ok(with_host(|h| h.to_number(&p))),
    }
}

/// `ToPropertyKey(v)` — ECMA-262 7.1.19. A symbol keeps its stable internal
/// key; anything else is `ToPrimitive(v, string)` then `ToString`, so
/// `obj[{ toString() { return 'k' } }]` really reads `obj.k`.
pub fn to_property_key(v: &Value) -> Result<String, String> {
    // One borrow for the overwhelmingly common primitive key (`a[i]`, `o[s]`,
    // `o[sym]`); only an object key pays for the conversion.
    if let Some(k) = with_host(|h| is_primitive(h, v).then(|| h.property_key(v))) {
        return Ok(k);
    }
    let p = to_primitive(v, "string")?;
    Ok(with_host(|h| h.str_of(&p)))
}

/// Whether `h.get(v)` is any callable kind. A Proxy is callable exactly when its
/// target is (10.5: the `[[Call]]` slot is installed only for a callable
/// target), so `typeof` and every `is_callable` guard agree on one answer.
pub fn is_callable(h: &JsHost, v: &Value) -> bool {
    match h.get(v) {
        // Not every builtin is a function: the namespace objects (`Math`,
        // `require('fs')`) and the `<Ctor>.prototype` handles are data, and
        // calling one is a `TypeError` in node exactly as `typeof` says.
        Some(JsObj::Builtin(n)) => builtin_is_callable(n),
        Some(JsObj::Func(_))
        | Some(JsObj::BoundMethod { .. })
        | Some(JsObj::BoundFunc { .. })
        | Some(JsObj::Class(_)) => true,
        Some(JsObj::Proxy { target, .. }) => is_callable(h, target),
        _ => false,
    }
}

/// Walk `recv`'s own props then its prototype chain for `key`, returning the
/// stored value (methods, inherited data props). Does NOT invoke accessors.
/// A PROTOCOL lookup — `Symbol.toPrimitive`, `Symbol.hasInstance`, `toJSON`,
/// `then` and the rest — which the spec performs with `[[Get]]`.
///
/// That distinction only shows on a PROXY: `lookup_chain` walks the property
/// map and never asks the handler, so a proxy supplying a protocol method
/// through its `get` trap was invisible and the operation fell back to the
/// default. Everything else takes the cheap chain walk.
pub fn protocol_lookup(v: &Value, key: &str) -> Result<Option<Value>, String> {
    if with_host(|h| h.kind_of(v)) == Some(ObjKind::Proxy) {
        let got = crate::builtins::get_property(v, key)?;
        return Ok((!matches!(got, Value::Undef)).then_some(got));
    }
    // A builtin `os` function's own `[Symbol.toPrimitive]` lives in no property
    // map; the namespace read synthesizes it.
    if key == "@@toPrimitive" {
        if let Some(JsObj::Builtin(n)) = with_host(|h| h.get(v).cloned()) {
            if n.starts_with("os.") {
                let got = crate::builtins::namespace_property(&n, key);
                if !matches!(got, Value::Undef) {
                    return Ok(Some(got));
                }
            }
        }
    }
    Ok(with_host(|h| lookup_chain(h, v, key)))
}

pub fn lookup_chain(h: &JsHost, recv: &Value, key: &str) -> Option<Value> {
    if let Some(JsObj::Object(p)) = h.get(recv) {
        if let Some(v) = p.get(key) {
            return Some(v.clone());
        }
    }
    let mut cur = h.proto_of(recv);
    while let Some(p) = cur {
        // A chain link may be a plain object OR a function/class (the `router`
        // package sets `Router.prototype = function(){}` and hangs its methods off
        // that function, so the methods live in the fn-prop side table).
        match h.get(&p) {
            Some(JsObj::Object(props)) => {
                if let Some(v) = props.get(key) {
                    return Some(v.clone());
                }
            }
            Some(JsObj::Func(_)) | Some(JsObj::Class(_)) => {
                if let Some(v) = h.fn_prop(&p, key) {
                    return Some(v);
                }
            }
            // An intrinsic prototype kept as a namespace handle
            // (`Iterator.prototype`, `Array.prototype`): what a script
            // assigned onto it lives in the namespace's side table, so
            // `Object.create(Array.prototype)` inherits a patched member.
            Some(JsObj::Builtin(ns)) => {
                if let Some(v) = h.builtin_static(ns, key) {
                    return Some(v);
                }
            }
            _ => {}
        }
        cur = h.proto_of(&p);
    }
    None
}

/// Find a getter/setter accessor for `key` on `recv` or up its prototype chain.
///
/// `None` as well where a data property nearer than the accessor shadows it:
/// `get x() { Object.defineProperty(this, 'x', { value }) }`, the memoizing
/// getter, reads the value from then on.
pub fn lookup_accessor(
    h: &JsHost,
    recv: &Value,
    key: &str,
) -> Option<(Option<Value>, Option<Value>)> {
    let mut cur = Some(recv.clone());
    while let Some(p) = cur {
        if let Some(a) = h.own_accessor(&p, key) {
            return Some(a);
        }
        if h.owns_data(&p, key) {
            return None;
        }
        cur = h.proto_of(&p);
    }
    // A STATIC accessor declared by an ancestor class. A subclass reaches its
    // parent's statics through `ClassVal.parent`, not the `protos` map the walk
    // above reads — classes are not linked there, so that walk ended at once.
    // Static methods and fields already inherited because `class_static` does
    // this same parent walk for `fn_prop`; only accessors had no equivalent:
    //
    //     class Base { static get kind() { return 'base' } }
    //     class Sub extends Base {}
    //     Sub.plain()  // worked, a fn_prop
    //     Sub.kind     // undefined; node reads 'base'
    //
    // The caller invokes the getter with the class it was READ off as `this`,
    // so a getter reading `this.x` sees the subclass, per 10.2.4.
    let mut cls = recv.clone();
    while let Some(JsObj::Class(_)) = h.get(&cls) {
        // A data property nearer than the accessor shadows it.
        if h.fn_prop(&cls, key).is_some() {
            return None;
        }
        let Some(parent) = h.class_ctor_parent(&cls) else {
            break;
        };
        if let Some(a) = h.own_accessor(&parent, key) {
            return Some(a);
        }
        cls = parent;
    }
    None
}

/// Register a builtin error prototype (for `instanceof Error` etc.).
pub fn set_error_proto(name: &str, proto: Value) {
    with_host(|h| {
        h.error_protos.insert(name.to_string(), proto);
    });
}
pub fn error_proto(name: &str) -> Option<Value> {
    with_host(|h| h.error_protos.get(name).cloned())
}
/// Error prototype lookup with a borrowed host (used inside a `with_host` block).
pub fn error_proto_of(h: &JsHost, name: &str) -> Option<Value> {
    h.error_protos.get(name).cloned()
}

impl JsHost {
    /// `Error.prototype.toString` for an object whose prototype chain reaches
    /// `Error.prototype`: `"Name"` with an empty message, else `"Name: message"`.
    /// `None` for anything that is not an error, so the caller keeps its own
    /// stringification.
    pub fn error_to_string(&self, v: &Value) -> Option<String> {
        let base = self.error_protos.get("Error")?;
        let mut cur = self.proto_of(v);
        let mut is_error = false;
        while let Some(p) = cur {
            if self.strict_eq(&p, base) {
                is_error = true;
                break;
            }
            cur = self.proto_of(&p);
        }
        if !is_error {
            return None;
        }
        let name = lookup_chain(self, v, "name")
            .map(|n| self.str_of(&n))
            .unwrap_or_else(|| "Error".into());
        let message = lookup_chain(self, v, "message")
            .map(|m| self.str_of(&m))
            .unwrap_or_default();
        // Node's internal coded errors override `toString` as
        // `${name} [${code}]: ${message}` (internal/errors.js NodeError). The
        // `@@nodeError` tag marks the errors `synth_error` built from a
        // `Name [ERR_CODE]: …` string, so a user error that merely has a `.code`
        // property still stringifies plainly.
        if let Some(JsObj::Object(p)) = self.get(v) {
            if p.contains_key("@@nodeError") {
                if let Some(code) = p.get("code").map(|c| self.str_of(c)) {
                    return Some(format!("{name} [{code}]: {message}"));
                }
            }
        }
        Some(match (name.is_empty(), message.is_empty()) {
            (true, _) => message,
            (false, true) => name,
            (false, false) => format!("{name}: {message}"),
        })
    }
}

/// The set of builtin error constructor names forming the error hierarchy.
pub const ERROR_NAMES: &[&str] = &[
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "EvalError",
    "URIError",
    "AggregateError",
    // `assert`'s error class. It is NOT a global (node exposes it only as
    // `assert.AssertionError`, and `GLOBAL_FUNCS` is a separate table), but it
    // has to be a name `synth_error` recognizes: without it the head
    // `AssertionError [ERR_ASSERTION]: …` failed the class check and fell into
    // the `Error` branch with the WHOLE head kept as the message, so `e.name`
    // was `Error` and `e.message` carried a prefix node keeps out of it.
    "AssertionError",
    // The WHATWG error class `AbortSignal.reason` carries. Unlike the others its
    // `name` comes from the SECOND constructor argument rather than from the
    // class, so its prototype keeps the base default and each instance stamps
    // its own name into an internal slot.
    "DOMException",
];

impl JsHost {
    /// Lazily build the builtin error prototype chain: `Error.prototype →
    /// Object.prototype`, and every specific error's prototype → `Error.prototype`.
    /// Populated once; instances link to these so `e instanceof TypeError` and
    /// `e instanceof Error` both hold.
    /// The real `Buffer.prototype` object, building the
    /// `Buffer.prototype → Uint8Array.prototype → Object.prototype` chain on
    /// first use.
    ///
    /// A `Buffer` used to be a bare tagged object with no `[[Prototype]]` at
    /// all, so `Object.getPrototypeOf(buf) === Buffer.prototype` read false and
    /// `instanceof` had to be special-cased around it. Each prototype is a
    /// genuine object carrying `@proto:<Ctor>:<method>` thunks for its instance
    /// methods, so `Buffer.prototype.slice.call(buf, 1)` still dispatches the
    /// way it did when `Buffer.prototype` was a `Builtin` namespace.
    pub fn ensure_native_protos(&mut self) {
        // The wrapper prototypes share this registry and this guard would skip
        // them, so they are built through their own.
        self.ensure_wrapper_protos();
        self.ensure_function_kind_protos();
        if self.native_protos.contains_key("Buffer") {
            return;
        }
        let obj_proto = self.object_proto();
        // `Object.prototype` is the one builtin prototype that already existed as
        // a real object (it is the chain root). Register it so `Object.prototype`
        // reads resolve to THAT object rather than a fresh `Builtin` namespace —
        // otherwise `Object.getPrototypeOf(C.prototype) === Object.prototype`
        // compares a real object against a thunk and reads false.
        self.native_protos
            .insert("Object".to_string(), obj_proto.clone());
        for m in crate::builtins::OBJECT_PROTO_METHODS {
            let thunk = self.alloc(JsObj::Builtin(format!("@proto:Object:{m}")));
            if let Some(JsObj::Object(p)) = self.get_mut(&obj_proto) {
                p.insert((*m).to_string(), thunk);
            }
            self.hide_prop(&obj_proto, m);
        }
        // `Buffer.prototype → Uint8Array.prototype → %TypedArray%.prototype →
        // Object.prototype`, which is the chain node v26.7.0 really has. The
        // shared iteration methods (`every`, `map`, `filter`, …) live on the
        // `%TypedArray%.prototype` intermediate, NOT on `Uint8Array.prototype`:
        // measured, `Uint8Array.prototype.hasOwnProperty('every')` is false in
        // Node while the intermediate owns it. `%TypedArray%` is not a global,
        // so it is reachable only by walking the chain — exactly as in Node.
        // Every element kind gets its own prototype hanging off the shared
        // intermediate, so `Object.getPrototypeOf(new Int32Array(1))` is
        // `Int32Array.prototype` rather than some other kind's. Linking them all
        // to `Uint8Array.prototype` would have been the easy version and would
        // have made an `Int32Array` claim the wrong prototype.
        let mut chain: Vec<(&str, Value)> = vec![("TypedArray", obj_proto)];
        for kind in crate::stdlib::typedarray::ELEMENT_KINDS {
            chain.push((kind, Value::Undef)); // parent: %TypedArray%.prototype
        }
        // `Buffer.prototype`'s parent is `Uint8Array.prototype` specifically.
        chain.push(("Buffer", Value::Undef));
        let mut prev: Option<Value> = None;
        for (ctor, parent) in chain.drain(..) {
            let proto = self.new_object(IndexMap::new());
            // Each kind hangs off the shared intermediate; `Buffer` hangs off
            // `Uint8Array.prototype`; the intermediate itself off
            // `Object.prototype`.
            let parent = match ctor {
                "TypedArray" => parent,
                "Buffer" => self
                    .native_protos
                    .get("Uint8Array")
                    .cloned()
                    .unwrap_or_else(|| prev.clone().expect("intermediate built first")),
                _ => self
                    .native_protos
                    .get("TypedArray")
                    .cloned()
                    .unwrap_or_else(|| prev.clone().expect("intermediate built first")),
            };
            self.set_proto(&proto, parent);
            // `%TypedArray%.prototype` has no reachable constructor global, so
            // it gets no `constructor` slot (Node's is the anonymous
            // `%TypedArray%` intrinsic).
            if ctor != "TypedArray" {
                let ctor_val = self.alloc(JsObj::Builtin(ctor.to_string()));
                if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                    p.insert("constructor".into(), ctor_val);
                }
                self.hide_prop(&proto, "constructor");
            }
            let methods: &[&str] = match ctor {
                "Buffer" => crate::stdlib::buffer::INSTANCE_METHODS,
                "TypedArray" => crate::stdlib::typedarray::PROTOTYPE_METHODS,
                // `Uint8Array` alone owns the base64/hex pair — no other view
                // has them, which is the whole reason they cannot live on the
                // shared `%TypedArray%` prototype above.
                "Uint8Array" => crate::stdlib::typedarray::UINT8_PROTOTYPE_METHODS,
                // Every other kind's prototype owns no methods; it inherits them
                // from the intermediate above. It does own `BYTES_PER_ELEMENT`,
                // which is per-kind and which Node really keeps there (measured:
                // `Uint8Array.prototype.hasOwnProperty('BYTES_PER_ELEMENT')`).
                _ => &[],
            };
            if crate::stdlib::typedarray::ELEMENT_KINDS.contains(&ctor) {
                let bpe = Value::Float(crate::stdlib::typedarray::bytes_per_element(ctor) as f64);
                if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                    p.insert("BYTES_PER_ELEMENT".into(), bpe);
                }
                self.hide_prop(&proto, "BYTES_PER_ELEMENT");
            }
            // The intermediate also owns `[Symbol.iterator]` (the same function
            // as its `values`): the generated table lists it, and
            // `getOwnPropertySymbols` already reported it, but the READ found
            // no entry and answered `undefined`.
            let symbol_methods = match ctor {
                "TypedArray" => crate::builtins::proto_symbol_methods(ctor)
                    .into_iter()
                    .filter(|m| *m == "@@iterator")
                    .collect(),
                _ => Vec::new(),
            };
            for m in methods.iter().copied().chain(symbol_methods) {
                let thunk = self.alloc(JsObj::Builtin(format!("@proto:{ctor}:{m}")));
                if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                    p.insert(m.to_string(), thunk);
                }
                self.hide_prop(&proto, m);
            }
            self.native_protos.insert(ctor.to_string(), proto.clone());
            prev = Some(proto);
        }
    }

    /// `String.prototype`, `Number.prototype` and `Boolean.prototype` as REAL
    /// objects.
    ///
    /// A wrapper built by `new String("a")` needs a genuine `[[Prototype]]`
    /// link: `Builtin("String.prototype")` is a thunk namespace that cannot
    /// appear on a prototype chain, so `Object.getPrototypeOf(w) ===
    /// String.prototype` and `w instanceof String` both read false while the
    /// wrapper's methods still resolved through the string funnel. Registering
    /// them here puts them on the same footing as `Buffer.prototype`.
    /// `GeneratorFunction.prototype`, `AsyncFunction.prototype` and
    /// `AsyncGeneratorFunction.prototype` — the intrinsics a generator or async
    /// function's `[[Prototype]]` really points at.
    ///
    /// None are globals (node exposes them only through
    /// `Object.getPrototypeOf(function*(){}).constructor`), so they live here
    /// rather than among the wrapper constructors. Each hangs off
    /// `Function.prototype` and carries the `Symbol.toStringTag` that names it.
    pub fn ensure_function_kind_protos(&mut self) {
        if self.native_protos.contains_key("GeneratorFunction") {
            return;
        }
        let base = self
            .native_protos
            .get("Function")
            .cloned()
            .unwrap_or_else(|| self.object_proto());
        for ctor in [
            "GeneratorFunction",
            "AsyncFunction",
            "AsyncGeneratorFunction",
        ] {
            let proto = self.new_object(IndexMap::new());
            self.set_proto(&proto, base.clone());
            let ctor_val = self.alloc(JsObj::Builtin(ctor.to_string()));
            let tag = self.new_str(ctor);
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert("constructor".into(), ctor_val);
                p.insert("@@toStringTag".into(), tag);
            }
            self.hide_prop(&proto, "constructor");
            self.hide_prop(&proto, "@@toStringTag");
            self.native_protos.insert(ctor.to_string(), proto);
        }
        self.ensure_generator_protos();
        self.ensure_iterator_protos();
    }

    /// `%ArrayIteratorPrototype%`, `%MapIteratorPrototype%`,
    /// `%SetIteratorPrototype%`, `%StringIteratorPrototype%` and
    /// `%RegExpStringIteratorPrototype%` (ECMA-262 23.1.5.2, 24.1.5.2,
    /// 24.2.6.2, 22.1.5.1, 22.2.9.2): each owns `next` and a non-writable
    /// `@@toStringTag`, and inherits from `Iterator.prototype`. A built-in
    /// iterator reported `Iterator.prototype` itself as its prototype, so the
    /// standard probe `Object.getPrototypeOf(Object.getPrototypeOf([].values()))
    /// === Iterator.prototype` was false. Keyed in `native_protos` by
    /// [`ITERATOR_PROTOS`]'s first column; `alloc_iter` and `collection_iterator`
    /// link each new iterator to one by brand.
    fn ensure_iterator_protos(&mut self) {
        self.well_known_symbol("toStringTag");
        let fixed = PropAttrs {
            writable: false,
            enumerable: false,
            configurable: true,
        };
        for (key, tag) in ITERATOR_PROTOS {
            let proto = self.new_object(IndexMap::new());
            let iter_proto = self.alloc(JsObj::Builtin("Iterator.prototype".into()));
            self.set_proto(&proto, iter_proto);
            let next = self.alloc(JsObj::Builtin(format!("@proto:{key}:next")));
            let tag = self.new_str(*tag);
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert("next".into(), next);
                p.insert("@@toStringTag".into(), tag);
            }
            self.hide_prop(&proto, "next");
            self.set_prop_attrs(&proto, "@@toStringTag", fixed);
            self.native_protos.insert((*key).into(), proto);
        }
    }

    /// Allocate a built-in iterator (`JsObj::Iter`) linked to its kind's
    /// intrinsic prototype, so a read, `in`, `instanceof` and a patched
    /// `next` all see the chain `Object.getPrototypeOf` reports.
    pub fn alloc_iter(&mut self, it: JsObj) -> Value {
        let v = self.alloc(it);
        if let Some(key) = self.iterator_proto_key(&v) {
            if !self.native_protos.contains_key(key) {
                self.ensure_native_protos();
            }
            if let Some(p) = self.native_proto(key) {
                self.set_proto(&v, p);
            }
        }
        v
    }

    /// The [`ITERATOR_PROTOS`] key of the intrinsic prototype a built-in
    /// iterator inherits from, read with the borrow held. `None` for anything
    /// that is not one of those five iterator kinds.
    pub fn iterator_proto_key(&self, v: &Value) -> Option<&'static str> {
        let brand = match self.get(v)? {
            JsObj::Iter { array: Some(_), .. } => "Array Iterator",
            JsObj::Iter { brand: Some(b), .. } => b,
            JsObj::Object(_) => match crate::builtins::collection_iterator_view(self, v)?.0 {
                "Map Iterator" | "Map Entries" => "Map Iterator",
                _ => "Set Iterator",
            },
            _ => return None,
        };
        ITERATOR_PROTOS
            .iter()
            .find(|(_, tag)| *tag == brand)
            .map(|(key, _)| *key)
    }

    /// `%AsyncIteratorPrototype%`, `%GeneratorPrototype%` and
    /// `%AsyncGeneratorPrototype%` (ECMA-262 27.1.3, 27.5.1, 27.6.1), hung off
    /// `GeneratorFunction.prototype.prototype` and
    /// `AsyncGeneratorFunction.prototype.prototype`.
    ///
    /// Each generator function's own `prototype` inherits from the matching
    /// one, and each generator object from its function's `prototype`, so
    /// `Object.getPrototypeOf(Object.getPrototypeOf(async function* () {})
    /// .prototype)` — the idiom node's own `lib/` uses to reach
    /// `%AsyncIteratorPrototype%` — is a real object with
    /// `[Symbol.asyncIterator]` and `[Symbol.asyncDispose]`. It read `null`.
    /// `%GeneratorPrototype%` inherits from `Iterator.prototype`.
    fn ensure_generator_protos(&mut self) {
        // The keys below are SYMBOL keys only once their well-known symbols
        // exist; `own_symbol_keys` cannot mint one, so listing these
        // prototypes before any script read `Symbol.asyncIterator` showed none.
        for s in ["asyncIterator", "asyncDispose", "toStringTag"] {
            self.well_known_symbol(s);
        }
        let attrs_fixed = PropAttrs {
            writable: false,
            enumerable: false,
            configurable: true,
        };
        let async_iter = self.new_object(IndexMap::new());
        let obj_proto = self.object_proto();
        self.set_proto(&async_iter, obj_proto);
        for m in ["@@asyncIterator", "@@asyncDispose"] {
            let thunk = self.alloc(JsObj::Builtin(format!("@proto:AsyncIterator:{m}")));
            if let Some(JsObj::Object(p)) = self.get_mut(&async_iter) {
                p.insert(m.into(), thunk);
            }
            self.hide_prop(&async_iter, m);
        }
        self.native_protos
            .insert("AsyncIterator".into(), async_iter.clone());
        let iter_proto = self.alloc(JsObj::Builtin("Iterator.prototype".into()));
        for (kind, fn_kind, parent) in [
            ("Generator", "GeneratorFunction", iter_proto),
            ("AsyncGenerator", "AsyncGeneratorFunction", async_iter),
        ] {
            let Some(fn_proto) = self.native_protos.get(fn_kind).cloned() else {
                continue;
            };
            let proto = self.new_object(IndexMap::new());
            self.set_proto(&proto, parent);
            let tag = self.new_str(kind);
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert("constructor".into(), fn_proto.clone());
            }
            for m in ["next", "return", "throw"] {
                let thunk = self.alloc(JsObj::Builtin(format!("@proto:{kind}:{m}")));
                if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                    p.insert(m.into(), thunk);
                }
                self.hide_prop(&proto, m);
            }
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert("@@toStringTag".into(), tag);
            }
            self.set_prop_attrs(&proto, "constructor", attrs_fixed);
            self.set_prop_attrs(&proto, "@@toStringTag", attrs_fixed);
            if let Some(JsObj::Object(p)) = self.get_mut(&fn_proto) {
                p.insert("prototype".into(), proto.clone());
            }
            self.set_prop_attrs(&fn_proto, "prototype", attrs_fixed);
            self.native_protos.insert(kind.into(), proto);
        }
    }

    pub fn ensure_wrapper_protos(&mut self) {
        if self.native_protos.contains_key("String") {
            return;
        }
        let obj_proto = self.object_proto();
        for ctor in ["String", "Number", "Boolean", "Symbol", "BigInt"] {
            let proto = self.new_object(IndexMap::new());
            self.set_proto(&proto, obj_proto.clone());
            let ctor_val = self.alloc(JsObj::Builtin(ctor.to_string()));
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert("constructor".into(), ctor_val);
            }
            self.hide_prop(&proto, "constructor");
            // The three conversions must be here because `Object.prototype`
            // also defines them: without a shadowing entry a wrapper would
            // inherit the object forms and `String(new String("a"))` would
            // report `[object Object]`.
            //
            // The REST are here because the prototype is a real object a script
            // can read a method OFF of. Only the three were installed, on the
            // reasoning that `charAt`/`toFixed`/… reach the primitive through
            // `call_method` anyway — true for `s.charAt(0)` and false for the
            // generic-borrowing form: `String.prototype.trim` read `undefined`,
            // so `String.prototype.trim.call(s)` — and `Number.prototype
            // .toFixed.call(n)`, and every `Array.prototype`-style borrow of a
            // wrapper method — threw. `Array.prototype`/`Object.prototype`
            // already carried their whole method set; these three did not.
            let methods: Vec<&str> = ["toString", "valueOf", "toLocaleString"]
                .into_iter()
                .chain(match ctor {
                    "String" => crate::builtins::STRING_PROTO_METHODS.iter().copied(),
                    "Number" => crate::builtins::NUMBER_PROTO_METHODS.iter().copied(),
                    _ => [].iter().copied(),
                })
                // The symbol-keyed methods come from the generated intrinsic
                // table, so this object advertises exactly the symbol methods
                // node defines on it — `String.prototype[Symbol.iterator]` was
                // `undefined` because only the string-keyed lists were walked.
                .chain(crate::builtins::proto_symbol_methods(ctor))
                .collect();
            let mut seen: Vec<&str> = Vec::new();
            for m in methods {
                if seen.contains(&m) {
                    continue;
                }
                seen.push(m);
                let thunk = self.alloc(JsObj::Builtin(format!("@proto:{ctor}:{m}")));
                if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                    p.insert(m.to_string(), thunk);
                }
                self.hide_prop(&proto, m);
            }
            // `Symbol.prototype` and `BigInt.prototype` are the two wrapper
            // prototypes that carry a `@@toStringTag`; the other three are
            // branded by their internal slot instead, and node reports
            // `undefined` for their tag. Without it
            // `Object.prototype.toString.call(Symbol.prototype)` read
            // `[object Object]` where node says `[object Symbol]`.
            if matches!(ctor, "Symbol" | "BigInt") {
                let tag = self.new_str(ctor.to_string());
                if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                    p.insert("@@toStringTag".into(), tag);
                }
                // Not `hide_prop`: a well-known `@@toStringTag` is read-only as
                // well as non-enumerable (20.4.3.6), and `hide_prop` leaves it
                // writable.
                self.set_prop_attrs(
                    &proto,
                    "@@toStringTag",
                    PropAttrs {
                        writable: false,
                        enumerable: false,
                        configurable: true,
                    },
                );
            }
            // `Symbol.prototype[@@toPrimitive]` (20.4.3.5) is what a string or
            // numeric conversion of a symbol reaches FIRST. Its absence was
            // observable in the failure wording: `String(Symbol.prototype)`
            // throws in node because `@@toPrimitive` rejects a non-Symbol
            // `this`, and here the conversion fell through to `toString` and
            // named that method in the message instead.
            if ctor == "Symbol" {
                let thunk = self.alloc(JsObj::Builtin("@proto:Symbol:@@toPrimitive".to_string()));
                if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                    p.insert("@@toPrimitive".into(), thunk);
                }
                self.hide_prop(&proto, "@@toPrimitive");
            }
            self.native_protos.insert(ctor.to_string(), proto);
        }
    }

    /// The cached template object for one tagged-template site, if it has been
    /// evaluated before.
    pub fn template_object(&self, key: (u64, u64)) -> Option<Value> {
        self.template_objects.get(&key).cloned()
    }
    /// Record the template object for one tagged-template site.
    pub fn set_template_object(&mut self, key: (u64, u64), v: Value) {
        self.template_objects.insert(key, v);
    }

    /// The real prototype object for a builtin exotic, if it has one.
    pub fn native_proto(&self, ctor: &str) -> Option<Value> {
        self.native_protos.get(ctor).cloned()
    }

    /// The constructor name whose `.prototype` object IS `v`, for a prototype
    /// this host built as a real object (`String.prototype`, `TypeError
    /// .prototype`, `Buffer.prototype`) rather than as a `Builtin` namespace.
    ///
    /// A prototype is an ORDINARY object: it carries no instance's internal
    /// slot, so `Object.prototype.toString.call(TypeError.prototype)` is
    /// `[object Object]` and not `[object Error]`. Nothing distinguished the two
    /// before, so the brand fell through to the "does it look like an Error"
    /// test and answered for the prototype as if it were an instance.
    pub fn intrinsic_proto_ctor(&self, v: &Value) -> Option<&str> {
        if !matches!(v, Value::Obj(_)) {
            return None;
        }
        self.native_protos
            .iter()
            .chain(self.error_protos.iter())
            .find(|(_, p)| *p == v)
            .map(|(name, _)| name.as_str())
    }

    /// The real `.prototype` object for a native stdlib constructor (`StringDecoder`,
    /// `Hash`, `URLSearchParams`, …), built on first read and cached.
    ///
    /// `Ctor.prototype` used to read `undefined` for every native class outside the
    /// hand-written `is_builtin_ctor` list, which broke the ES5 subclassing pattern
    /// that libraries still use. `iconv-lite`'s internal codec — reached from
    /// `raw-body` on every `express.json()` request — does exactly this:
    ///
    /// ```text
    /// var StringDecoder = require('string_decoder').StringDecoder;
    /// if (!StringDecoder.prototype.end) StringDecoder.prototype.end = function () {};
    /// function InternalDecoder(options, codec) { StringDecoder.call(this, codec.enc); }
    /// InternalDecoder.prototype = StringDecoder.prototype;
    /// ```
    ///
    /// The first line threw `Cannot read properties of undefined (reading 'end')`.
    ///
    /// Methods come from `stdlib::instance_method_lists`, the same table a method
    /// READ consults, so the prototype can never advertise a name the dispatcher
    /// does not implement. Each is the `@proto:<Ctor>:<method>` thunk that
    /// dispatches against its invoke-time `this`, so a subclass instance whose
    /// prototype IS this object gets the native implementation. Returns `None` for
    /// a tag with no instance methods, leaving those constructors as they were.
    pub fn ensure_ctor_proto(&mut self, ctor: &str) -> Option<Value> {
        if let Some(p) = self.native_protos.get(ctor) {
            return Some(p.clone());
        }
        // `Buffer` and the typed-array kinds belong to the chain
        // `ensure_native_protos` builds. Building one of them here first hung it
        // straight off `Object.prototype` AND registered it, which made that
        // chain's own `contains_key("Buffer")` guard skip the build for the rest
        // of the process: after `Buffer.from([1])`, `Buffer.prototype instanceof
        // Uint8Array` read false.
        if ctor == "Buffer"
            || ctor == "TypedArray"
            || crate::stdlib::typedarray::ELEMENT_KINDS.contains(&ctor)
        {
            self.ensure_native_protos();
            return self.native_protos.get(ctor).cloned();
        }
        let (own, emitter) = crate::stdlib::instance_method_lists(ctor);
        // A class can carry accessors and no methods at all
        // (`AsymmetricKeyObject` is only `asymmetricKeyType` and
        // `asymmetricKeyDetails`), so an empty method list does not mean there
        // is no prototype to build.
        let (accessor_list, _) = crate::stdlib::instance_accessors(ctor);
        if own.is_empty() && emitter.is_empty() && accessor_list.is_empty() {
            return None;
        }
        // A native class with a real PARENT hangs off that parent's prototype
        // rather than straight off `Object.prototype`. The stream hierarchy is
        // `Readable → Stream → EventEmitter`, which is what makes
        // `new Readable() instanceof Stream` hold and what an ES5 subclass
        // doing `Object.create(Stream.prototype)` inherits from.
        let parent_proto = match crate::stdlib::native_parent(ctor) {
            Some(p) => self
                .ensure_ctor_proto(p)
                .unwrap_or_else(|| self.object_proto()),
            None => self.object_proto(),
        };
        let proto = self.new_object(IndexMap::new());
        self.set_proto(&proto, parent_proto);
        let ctor_val = self.alloc(JsObj::Builtin(ctor.to_string()));
        if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
            p.insert("constructor".into(), ctor_val);
        }
        self.hide_prop(&proto, "constructor");
        // node's `EventEmitter.prototype` carries the three instance-field
        // defaults as ordinary data properties.
        if ctor == "EventEmitter" {
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert("_events".into(), Value::Undef);
                p.insert("_eventsCount".into(), Value::Float(0.0));
                p.insert("_maxListeners".into(), Value::Undef);
            }
        }
        // A prototype member is ENUMERABLE in node for every class but the few
        // written as ES classes, so `for (const k in url)` walks `href` and the
        // rest. Hiding all of them made that loop find nothing.
        let visible = crate::stdlib::instance_members_enumerable(ctor);
        let symbols = crate::builtins::proto_symbol_methods(ctor);
        for m in own.iter().chain(emitter.iter()).chain(symbols.iter()) {
            // An emitter method the class INHERITS lives on
            // `EventEmitter.prototype` alone (measured: `EMITTER_OVERRIDES`), so
            // it is the one function every emitter shares: `child.on ===
            // EventEmitter.prototype.on`.
            if ctor != "EventEmitter"
                && emitter.contains(m)
                && crate::stdlib::events::inherits_proto_method(ctor, m)
            {
                continue;
            }
            let thunk = self.alloc(JsObj::Builtin(format!("@proto:{ctor}:{m}")));
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert((*m).to_string(), thunk);
            }
            // A symbol-keyed member never enumerates.
            if !visible || m.starts_with("@@") {
                self.hide_prop(&proto, m);
            }
        }
        // Accessors and the class's `Symbol.toStringTag`, both of which live on
        // the PROTOTYPE in node — an instance owns neither.
        let (accessors, tag) = crate::stdlib::instance_accessors(ctor);
        for (key, settable) in accessors {
            let get = self.alloc(JsObj::Builtin(format!("@proto:{ctor}:@get@{key}")));
            let set =
                settable.then(|| self.alloc(JsObj::Builtin(format!("@proto:{ctor}:@set@{key}"))));
            self.set_accessor(&proto, key, Some(get), set);
            if !visible {
                self.hide_prop(&proto, key);
            }
        }
        for m in crate::stdlib::instance_late_methods(ctor) {
            let thunk = self.alloc(JsObj::Builtin(format!("@proto:{ctor}:{m}")));
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert((*m).to_string(), thunk);
            }
            if !visible {
                self.hide_prop(&proto, m);
            }
        }
        if !tag.is_empty() {
            let tag = self.new_str(tag.to_string());
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                p.insert("@@toStringTag".into(), tag);
            }
            self.hide_prop(&proto, "@@toStringTag");
        }
        // A class node models with interleaved methods and accessors lists its
        // members in node's order (measured: `CLASS_PROTO_ORDER`), not methods
        // first: `AbortSignal.prototype` is `constructor, aborted, reason, throwIfAborted, …`.
        let display = crate::stdlib::class_display_name(ctor);
        let t = crate::core_arity::CLASS_PROTO_ORDER;
        if let Ok(i) = t.binary_search_by(|(c, _)| (*c).cmp(display)) {
            if let Some(JsObj::Object(p)) = self.get_mut(&proto) {
                let mut ordered = IndexMap::with_capacity(p.len());
                for name in t[i].1 {
                    let marker = format!("{ORD_MARKER}{name}");
                    for k in [name.to_string(), marker] {
                        if let Some(v) = p.shift_remove(&k) {
                            ordered.insert(k, v);
                        }
                    }
                }
                ordered.extend(p.drain(..));
                *p = ordered;
            }
        }
        self.native_protos.insert(ctor.to_string(), proto.clone());
        Some(proto)
    }

    /// `<ErrorClass>.prototype`, once [`JsHost::ensure_error_protos`] has run.
    /// The error prototypes live in their own table, so `ensure_ctor_proto` —
    /// which answers from `native_protos` — does not find them.
    pub fn error_proto(&self, name: &str) -> Option<Value> {
        self.error_protos.get(name).cloned()
    }

    pub fn ensure_error_protos(&mut self) {
        if !self.error_protos.is_empty() {
            return;
        }
        let obj_proto = self.object_proto();
        // Error.prototype first (the shared base).
        let err_proto = self.new_object(IndexMap::new());
        self.set_proto(&err_proto, obj_proto);
        let nm = self.new_str("Error");
        let empty = self.new_str("");
        let ctor = self.alloc(JsObj::Builtin("Error".into()));
        // `Error.prototype.toString` (20.5.3.4) has to be an OWN property here,
        // not a fallback the stringifier applies when nothing else matches: it
        // exists precisely to shadow `Object.prototype.toString`. Without it,
        // the first read of `Error.prototype` or `Object.prototype` — which
        // `x instanceof Error` performs, so ordinary code triggers it —
        // materialised `Object.prototype.toString`, the chain lookup started
        // finding it, and `String(err)` flipped from `Error: m` to
        // `[object Error]` for the REST OF THE PROCESS, including errors
        // created before the read.
        let to_string = self.alloc(JsObj::Builtin("@proto:Error:toString".into()));
        if let Some(JsObj::Object(p)) = self.get_mut(&err_proto) {
            p.insert("name".into(), nm);
            p.insert("message".into(), empty);
            p.insert("constructor".into(), ctor);
            p.insert("toString".into(), to_string);
        }
        // Everything on `Error.prototype` is non-enumerable in V8.
        for k in ["name", "message", "constructor", "toString"] {
            self.hide_prop(&err_proto, k);
        }
        self.error_protos.insert("Error".into(), err_proto.clone());
        for name in &ERROR_NAMES[1..] {
            let p = self.new_object(IndexMap::new());
            self.set_proto(&p, err_proto.clone());
            let nm = self.new_str(*name);
            let ctor = self.alloc(JsObj::Builtin((*name).to_string()));
            if let Some(JsObj::Object(o)) = self.get_mut(&p) {
                o.insert("name".into(), nm);
                o.insert("constructor".into(), ctor);
            }
            self.hide_prop(&p, "name");
            self.hide_prop(&p, "constructor");
            self.error_protos.insert((*name).to_string(), p);
        }
    }
}

// ── Map/Set element access (used by builtins) ────────────────────────────────

impl JsHost {
    /// A function's `.length`: the count of leading params before the first one
    /// with a default or the rest element.
    pub fn func_arity(&self, v: &Value) -> usize {
        // 20.2.3.2: a bound function's `length` is the target's, less the
        // arguments already bound, floored at 0. Reporting 0 for every bound
        // function breaks arity dispatch — express picks error-handling
        // middleware with `fn.length === 4`, so a bound handler was never
        // recognised as one.
        if let Some(JsObj::BoundFunc { target, args, .. }) = self.get(v) {
            return self.func_arity(&target.clone()).saturating_sub(args.len());
        }
        // A builtin's arity is the specified one, so `Math.max.bind(null,1)`
        // reports 1 rather than the 0 a target of unknown arity would give.
        if let Some(JsObj::Builtin(n)) = self.get(v) {
            return crate::builtins::builtin_meta(n)
                .map(|(_, len)| len as usize)
                .unwrap_or(0);
        }
        let def_id = match self.get(v) {
            Some(JsObj::Func(f)) => Some(f.def_id),
            Some(JsObj::Class(c)) => match c.ctor.as_ref().and_then(|cf| self.get(cf)) {
                Some(JsObj::Func(f)) => Some(f.def_id),
                _ => None,
            },
            _ => None,
        };
        match def_id.and_then(|id| self.funcs.get(id)) {
            Some(def) => def
                .params
                .iter()
                .take_while(|p| !p.rest && !p.has_default)
                .count(),
            None => 0,
        }
    }

    pub fn is_map(&self, v: &Value) -> bool {
        matches!(self.get(v), Some(JsObj::Map { .. }))
    }
    pub fn is_set(&self, v: &Value) -> bool {
        matches!(self.get(v), Some(JsObj::Set { .. }))
    }
}

// ── promises & the event loop ────────────────────────────────────────────────

impl JsHost {
    /// Allocate a fresh pending promise, returning its heap value.
    pub fn new_promise(&mut self) -> Value {
        let id = self.promises.len() as u32;
        self.promises.push(PromiseCell {
            state: PromiseState::Pending,
            value: Value::Undef,
            reactions: Vec::new(),
            handled: false,
            await_pos: 0,
        });
        self.alloc(JsObj::Promise { id })
    }
    pub fn promise_id(&self, v: &Value) -> Option<u32> {
        match self.get(v) {
            Some(JsObj::Promise { id }) => Some(*id),
            _ => None,
        }
    }
    pub fn promise_state(&self, id: u32) -> PromiseState {
        self.promises[id as usize].state
    }
    pub fn promise_value(&self, id: u32) -> Value {
        self.promises[id as usize].value.clone()
    }
    pub fn promise_mark_handled(&mut self, id: u32) {
        self.promises[id as usize].handled = true;
    }
    /// Take the pending reactions of a promise (called on settle).
    pub fn take_reactions(&mut self, id: u32) -> Vec<PromiseReaction> {
        std::mem::take(&mut self.promises[id as usize].reactions)
    }
    pub fn add_reaction(&mut self, id: u32, r: PromiseReaction) {
        self.promises[id as usize].reactions.push(r);
    }
    pub fn settle_promise(&mut self, id: u32, state: PromiseState, value: Value) {
        let c = &mut self.promises[id as usize];
        if c.state != PromiseState::Pending {
            return; // already settled — resolve/reject are one-shot
        }
        c.state = state;
        c.value = value;
    }
    pub fn queue_micro(&mut self, cb: Value, args: Vec<Value>) {
        let frame = self.async_frame.clone();
        self.microtasks.push_back(Task::Js { cb, args, frame });
    }
    /// Deliver the callback of an asynchronous I/O operation that has already
    /// completed. node-js performs the operation synchronously, but the callback
    /// still belongs to the loop's POLL phase, not to the microtask queue: node
    /// runs it as a libuv completion, after the nextTick and promise jobs the
    /// starting code queued (`fs.stat(f, cb); Promise.resolve().then(p)` runs `p`
    /// first) and with a full microtask checkpoint after it.
    pub fn queue_io_callback(&mut self, cb: Value, args: Vec<Value>) {
        let frame = self.async_frame.clone();
        self.io_completions.push_back(Task::Js { cb, args, frame });
    }
    /// A native step delivered as an I/O completion, in the same poll-phase
    /// queue as [`JsHost::queue_io_callback`] (a `fs/promises` settlement).
    pub fn queue_io_native(&mut self, f: Box<dyn FnOnce() -> Result<(), String>>) {
        let frame = self.async_frame.clone();
        self.io_completions.push_back(Task::Native(f, frame));
    }
    pub fn queue_nexttick(&mut self, cb: Value, args: Vec<Value>) {
        let frame = self.async_frame.clone();
        self.nextticks.push_back(Task::Js { cb, args, frame });
    }
    /// Schedule a native (Rust) microtask — used by Promise reactions and async
    /// resumption.
    pub fn queue_micro_native(&mut self, f: Box<dyn FnOnce() -> Result<(), String>>) {
        let frame = self.async_frame.clone();
        self.microtasks.push_back(Task::Native(f, frame));
    }
    /// Schedule a macrotask. `interval` is the repeat period for `setInterval`
    /// (`None` for the one-shot `setTimeout`/`setImmediate`). Returns the timer
    /// id, which the `Timeout`/`Immediate` handle object carries so `clear*`,
    /// `ref`/`unref` and `refresh` can find this entry again.
    pub fn add_timer(
        &mut self,
        delay: f64,
        callback: Value,
        args: Vec<Value>,
        interval: Option<f64>,
    ) -> u64 {
        let id = self.next_timer;
        self.next_timer += 1;
        // Real deadline for the real-clock path; `setImmediate` (delay < 0) is
        // clamped to "now". Virtual-clock ordering still uses `delay`/`seq`.
        let deadline = Instant::now() + Duration::from_millis(delay.max(0.0) as u64);
        self.macrotasks.push(Timer {
            id,
            delay,
            seq: id,
            callback,
            args,
            cancelled: false,
            interval,
            refed: true,
            deadline,
            frame: self.async_frame.clone(),
            vdeadline: self.virtual_now + delay,
        });
        id
    }
    /// Re-arm a repeating timer that is about to fire, keeping its id (so a
    /// `clearInterval` from *inside* the callback cancels this very entry) and
    /// taking a fresh `seq` so same-delay peers still round-robin.
    ///
    /// Called BEFORE the callback runs: if it were called after, the entry would
    /// be absent while the callback executed and a `clearInterval(t)` there would
    /// cancel nothing, resurrecting an interval the program had stopped.
    fn rearm_timer(&mut self, t: &Timer, period: f64) {
        let seq = self.next_timer;
        self.next_timer += 1;
        let deadline = Instant::now() + Duration::from_millis(period.max(0.0) as u64);
        self.macrotasks.push(Timer {
            id: t.id,
            delay: t.delay,
            seq,
            callback: t.callback.clone(),
            args: t.args.clone(),
            cancelled: false,
            interval: Some(period),
            refed: t.refed,
            deadline,
            frame: t.frame.clone(),
            vdeadline: self.virtual_now + period,
        });
    }
    /// `timeout.ref()` / `timeout.unref()` — set the handle bit on a pending
    /// timer. A no-op once the timer has fired or been cleared (Node likewise
    /// treats `ref`/`unref` on a dead timer as inert).
    pub fn set_timer_refed(&mut self, id: u64, refed: bool) {
        for t in &mut self.macrotasks {
            if t.id == id && !t.cancelled {
                t.refed = refed;
            }
        }
    }
    /// `timeout.hasRef()` — whether a still-pending timer holds the loop open.
    /// A fired or cleared timer reports `false`, matching Node.
    pub fn timer_has_ref(&self, id: u64) -> bool {
        self.macrotasks
            .iter()
            .any(|t| t.id == id && !t.cancelled && t.refed)
    }
    /// `timeout.refresh()` — restart the countdown from now, as if the timer had
    /// just been scheduled.
    pub fn refresh_timer(&mut self, id: u64) {
        let now = Instant::now();
        for t in &mut self.macrotasks {
            if t.id == id && !t.cancelled {
                t.deadline = now + Duration::from_millis(t.delay.max(0.0) as u64);
                t.vdeadline = self.virtual_now + t.delay;
            }
        }
    }
    /// Clone the I/O sender for a background I/O thread.
    pub fn io_sender(&self) -> Sender<IoTask> {
        self.io_tx.clone()
    }
    /// Register a live handle (listener/socket/ref'd resource) keeping the loop
    /// alive.
    pub fn incr_handle(&mut self) {
        self.open_handles += 1;
    }
    /// Release a handle; the loop exits once this reaches `0` with empty queues.
    pub fn decr_handle(&mut self) {
        self.open_handles = self.open_handles.saturating_sub(1);
    }
    pub fn open_handles(&self) -> usize {
        self.open_handles
    }
    /// Pop the earliest timer whose real deadline is at or before `now` (I/O
    /// path). Ties break by `seq`.
    fn pop_due_timer(&mut self, now: Instant) -> Option<Timer> {
        let idx = self
            .macrotasks
            .iter()
            .enumerate()
            .filter(|(_, t)| !t.cancelled && t.deadline <= now)
            .min_by(|(_, a), (_, b)| a.deadline.cmp(&b.deadline).then(a.seq.cmp(&b.seq)))
            .map(|(i, _)| i);
        idx.map(|i| self.macrotasks.remove(i))
    }
    /// Time until the earliest pending timer's deadline (I/O path blocking bound),
    /// or `None` if no timers are pending. Clamped to `0` for already-due timers.
    fn next_timer_timeout(&self, now: Instant) -> Option<Duration> {
        self.macrotasks
            .iter()
            .filter(|t| !t.cancelled)
            .map(|t| t.deadline)
            .min()
            .map(|d| d.saturating_duration_since(now))
    }
    pub fn cancel_timer(&mut self, id: u64) {
        for t in &mut self.macrotasks {
            if t.id == id {
                t.cancelled = true;
            }
        }
    }
    fn pop_next_timer(&mut self) -> Option<Timer> {
        // Earliest (vdeadline, seq) fires first — a deterministic virtual
        // clock, advanced to each timer's deadline as it fires.
        let idx = self
            .macrotasks
            .iter()
            .enumerate()
            .filter(|(_, t)| !t.cancelled)
            .min_by(|(_, a), (_, b)| {
                a.vdeadline
                    .partial_cmp(&b.vdeadline)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.seq.cmp(&b.seq))
            })
            .map(|(i, _)| i)?;
        let t = self.macrotasks.remove(idx);
        self.virtual_now = self.virtual_now.max(t.vdeadline);
        Some(t)
    }
    fn next_microtask(&mut self) -> Option<Task> {
        // Node's `processTicksAndRejections` runs in ROUNDS: drain the nextTick
        // queue, then drain the microtask queue in full, then repeat if the
        // microtasks queued more ticks. A tick queued from INSIDE a microtask
        // therefore waits for the rest of that microtask queue.
        //
        // Preferring ticks on every step interleaved the two, so
        // `Promise.resolve().then(() => process.nextTick(f))` ran `f` before the
        // promise callbacks queued behind it — the one ordering difference a
        // library scheduling work from a `.then` can actually observe.
        if !self.draining_micro {
            if let Some(t) = self.nextticks.pop_front() {
                return Some(t);
            }
        }
        if let Some(t) = self.microtasks.pop_front() {
            // Stay in the microtask phase until this queue is exhausted —
            // INCLUDING jobs the task about to run queues itself, which V8's
            // `RunMicrotasks` also drains before returning. Clearing the flag
            // when the queue looked empty at POP time let a tick queued by the
            // last job's own continuation jump ahead of the jobs that
            // continuation queued (`await null; process.nextTick(t);
            // queueMicrotask(q)` ran `t` before `q`).
            self.draining_micro = true;
            return Some(t);
        }
        self.draining_micro = false;
        self.nextticks.pop_front()
    }
    fn has_microtasks(&self) -> bool {
        !self.nextticks.is_empty() || !self.microtasks.is_empty()
    }
    fn next_io_completion(&mut self) -> Option<Task> {
        self.io_completions.pop_front()
    }
    /// Node's loop-alive test: queued jobs, an open handle, a referenced timer,
    /// or an I/O completion still waiting for its callback.
    fn loop_alive(&self) -> bool {
        self.has_microtasks()
            || !self.io_completions.is_empty()
            || self.open_handles() > 0
            || self.has_refed_macrotasks()
    }
    /// Whether any pending timer is *referenced* — the timer half of Node's
    /// handle count. Only these keep the loop alive; unref'd timers still fire
    /// while something else holds the loop open, but never hold it themselves.
    fn has_refed_macrotasks(&self) -> bool {
        self.macrotasks.iter().any(|t| !t.cancelled && t.refed)
    }
    /// Whether any pending timer repeats. A repeating timer cannot run on the
    /// virtual clock: virtual time never advances, so the interval would re-arm
    /// at the same instant forever, spinning a core and starving every
    /// longer-delay timer behind it. Its presence forces the real clock.
    fn has_pending_interval(&self) -> bool {
        self.macrotasks
            .iter()
            .any(|t| !t.cancelled && t.interval.is_some())
    }
}

/// Drive the event loop to quiescence.
///
/// **Liveness** is Node's handle count: the loop runs while a microtask is
/// pending, an open handle is registered (a listening server, a live socket, an
/// in-flight async op), or a *referenced* timer is still pending. That last term
/// is what makes `setInterval(fn, 1000)` hold the process open forever, as it
/// does in Node — the interval re-arms itself, so a ref'd timer is always
/// pending and the loop never reaches its exit condition.
///
/// Two **clock regimes**, selected per iteration:
///
/// - **Virtual clock** (no open handles and no repeating timer): the original
///   deterministic path — fire the earliest `(delay, seq)` timer immediately, no
///   real waiting. Parity output and test speed for ordinary `setTimeout`
///   scripts are unchanged.
/// - **Real clock** (an open handle, or any pending interval): fire every timer
///   whose wall-clock deadline has passed, then BLOCK on the I/O channel
///   (`recv_timeout` bounded by the next deadline, or unbounded `recv` if no
///   timers) and run the received `IoTask` on the main thread. The host keeps
///   its own `Sender`, so `recv` never disconnects while the process should stay
///   alive.
///
///   A repeating timer *must* take this path: virtual time never advances, so an
///   interval on the virtual clock would re-fire at the same instant forever,
///   spinning a core and starving every longer-delay timer behind it.
///
/// Errors thrown by a task/timer/I/O dispatch abort the loop (uncaught → surfaced).
pub fn run_event_loop() -> Result<(), String> {
    // Own the receiver for the loop's duration (blocking `recv` cannot hold a
    // host borrow); restore it afterward so a re-entrant run reuses the channel.
    let rx = with_host(|h| h.io_rx.take());
    let result = drive_event_loop(rx.as_ref());
    with_host(|h| h.io_rx = rx);
    result
}

fn drive_event_loop(rx: Option<&Receiver<IoTask>>) -> Result<(), String> {
    loop {
        // 1) Exhaust the microtask queue (nextTick before promise reactions),
        //    then report anything that rejected with nobody watching.
        while let Some(task) = with_host(|h| h.next_microtask()) {
            task.run()?;
        }
        check_unhandled_rejections()?;

        // 2) Liveness (Node's handle count). Nothing referenced left to do ⇒ the
        //    process exits, dropping any unref'd timers still pending — which is
        //    why `setTimeout(fn, 1000).unref()` never fires, while an unref'd
        //    timer behind a ref'd one does.
        let alive = with_host(|h| h.loop_alive());
        if !alive {
            break;
        }

        // 3) Poll phase for I/O that has already completed: one callback per
        //    turn, so the microtask checkpoint above runs between callbacks.
        //    Ahead of the timers, matching what node reports for an fs callback
        //    and a `setTimeout(0)`/`setImmediate` scheduled alongside it.
        if let Some(task) = with_host(|h| h.next_io_completion()) {
            task.run()?;
            continue;
        }

        // 4) Pick the clock regime for this turn.
        let virtual_clock = with_host(|h| h.open_handles() == 0 && !h.has_pending_interval());
        if virtual_clock {
            // ── virtual-clock regime (unchanged for one-shot timers) ─────────
            match with_host(|h| h.pop_next_timer()) {
                Some(t) => fire_timer(t)?,
                // Unreachable while `alive` holds (a ref'd timer must exist),
                // but exiting is the safe reading of "nothing left to run".
                None => break,
            }
            continue;
        }

        // ── real-clock / blocking-I/O regime ─────────────────────────────────
        let now = Instant::now();
        if let Some(t) = with_host(|h| h.pop_due_timer(now)) {
            fire_timer(t)?;
            continue; // re-drain microtasks, re-check deadlines
        }
        // Nothing due and no pending microtasks: block for the next I/O event,
        // bounded by the soonest timer deadline so due timers still fire on time.
        let rx = rx.expect("blocking-I/O regime requires the I/O receiver");
        let timeout = with_host(|h| h.next_timer_timeout(now));
        let recv = match timeout {
            Some(d) => rx.recv_timeout(d),
            None => rx
                .recv()
                .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
        };
        match recv {
            Ok(task) => task()?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {} // a timer is now due
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break, // no senders left
        }
    }
    Ok(())
}

/// Run one due timer's callback, first re-arming it if it repeats.
///
/// The re-arm happens BEFORE the callback runs so that a `clearInterval(t)`
/// issued from inside that callback cancels the next occurrence. Re-arming
/// afterwards would leave the interval absent from the queue for the duration of
/// its own callback, so the `clear` would match nothing and the freshly pushed
/// entry would resurrect an interval the program had just stopped.
fn fire_timer(t: Timer) -> Result<(), String> {
    if let Some(period) = t.interval {
        with_host(|h| h.rearm_timer(&t, period));
    }
    in_frame(t.frame, || invoke(&t.callback, t.args, None))?;
    Ok(())
}

// ── async functions & promise resolution (native) ────────────────────────────

/// Drive a freshly-built async coroutine and return its result promise.
fn run_async(gen: Value) -> Value {
    let result = with_host(|h| h.new_promise());
    let rid = with_host(|h| h.promise_id(&result).unwrap());
    drive_async(gen, rid, Value::Undef);
    result
}

/// Resume an async coroutine one step, wiring `await` continuations to promise
/// settlement.
fn drive_async(gen: Value, rid: u32, send: Value) {
    let step = gen_resume(&gen, send);
    with_host(|h| h.promises[rid as usize].await_pos = AWAIT_POS.with(|p| p.replace(0)));
    match step {
        Ok(GenStep::Yield(awaited)) => {
            let ap = promise_of(&awaited);
            let aid = with_host(|h| h.promise_id(&ap).unwrap());
            let gen2 = gen.clone();
            subscribe_native(
                aid,
                Box::new(move |state, val| {
                    // Resume the coroutine with a `[tag, value]` packet the AWAIT
                    // op unwraps (tag 1 ⇒ the awaited promise rejected → throw).
                    let tag = if state == PromiseState::Rejected {
                        1.0
                    } else {
                        0.0
                    };
                    let packet = with_host(|h| h.new_array(vec![Value::Float(tag), val]));
                    drive_async(gen2, rid, packet);
                    Ok(())
                }),
            );
        }
        Ok(GenStep::Done(v)) => resolve_promise_val(rid, v),
        Err(e) => {
            let ev = take_exc_or_error(&e);
            reject_promise_val(rid, ev);
        }
    }
}

/// The AWAIT op body (runs inside the async coroutine): suspend, yielding the
/// awaited value; on resume, unwrap the settlement packet (throwing on reject).
///
/// `pos` is the `await` keyword's source position, which the driver records
/// on the body's result promise while it is suspended there.
pub fn await_value(awaited: Value, pos: u32) -> Result<Value, String> {
    // Inside an `async function*`, `await` and `yield` share one coroutine
    // yielder, so an awaited value has to be tagged or the driver would hand it
    // to the consumer as if the body had yielded it.
    let awaited = match CUR_GEN.with(|c| c.get()) {
        Some(id) if with_host(|h| h.generators[id as usize].async_gen) => with_host(|h| {
            let mut m = IndexMap::new();
            m.insert(AWAIT_MARKER.to_string(), awaited);
            h.new_object(m)
        }),
        _ => awaited,
    };
    AWAIT_POS.with(|p| p.set(pos));
    let packet = gen_yield(awaited)?;
    let items = with_host(|h| h.iter_vec(&packet)).unwrap_or_default();
    let tag = items
        .first()
        .map(|v| with_host(|h| h.to_number(v)))
        .unwrap_or(0.0);
    let val = items.get(1).cloned().unwrap_or(Value::Undef);
    if tag == 1.0 {
        with_host(|h| h.exc = Some(val.clone()));
        Err(with_host(|h| crate::builtins::error_string(h, &val)))
    } else {
        Ok(val)
    }
}

thread_local! {
    /// The position of the `await` a coroutine has just suspended in, handed
    /// from [`await_value`] (inside the coroutine) to the driver that resumed
    /// it, which takes it on the yield.
    static AWAIT_POS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The `await` position the async body settling promise `p` is suspended in,
/// or 0.
pub fn suspended_await_pos(p: &Value) -> u32 {
    with_host(|h| {
        h.promise_id(p)
            .map_or(0, |id| h.promises[id as usize].await_pos)
    })
}

/// Hidden key marking an `await` suspension inside an async generator.
const AWAIT_MARKER: &str = "@@await";

/// The operand of an `await` suspension, or `None` for a real `yield`.
fn await_marker(v: &Value) -> Option<Value> {
    with_host(|h| match h.get(v) {
        Some(JsObj::Object(props)) if props.len() == 1 => props.get(AWAIT_MARKER).cloned(),
        _ => None,
    })
}

/// `AsyncGeneratorEnqueue` — queue one request against an `async function*` and
/// hand back the promise its `{value, done}` record (or rejection) will settle.
///
/// All three of `.next`, `.return` and `.throw` come through here, so a request
/// never resumes the body while an earlier one is still suspended on an
/// internal `await`.
pub fn async_gen_enqueue(gen: &Value, req: GenReq) -> Value {
    let step = with_host(|h| h.new_promise());
    let sid = with_host(|h| h.promise_id(&step).unwrap());
    let id = match with_host(|h| match h.get(gen) {
        Some(JsObj::Generator { id }) => Some(*id),
        _ => None,
    }) {
        Some(id) => id,
        None => return step,
    };
    with_host(|h| h.generators[id as usize].queue.push_back((req, sid)));
    pump_async_gen(gen.clone(), id);
    step
}

/// One `.next(v)` of an `async function*`.
pub fn async_gen_step(gen: &Value, send: Value) -> Value {
    async_gen_enqueue(gen, GenReq::Next(send))
}

/// `AsyncGeneratorResumeNext`: start the oldest queued request, unless one is
/// already in flight (the body may only be resumed by one request at a time).
fn pump_async_gen(gen: Value, id: u32) {
    if with_host(|h| h.generators[id as usize].running) {
        return;
    }
    let Some((req, sid)) = with_host(|h| h.generators[id as usize].queue.pop_front()) else {
        return;
    };
    with_host(|h| h.generators[id as usize].running = true);
    start_async_gen_req(gen, sid, req);
}

/// Begin one queued request: resume the body with the completion it carries,
/// then hand the outcome to the shared continuation.
///
/// A RETURN completion always Awaits its value before the body sees it — via
/// `AsyncGeneratorUnwrapYieldResumption` (ECMA-262 27.6.3.7) when the generator
/// is suspended at a `yield`, and via `AsyncGeneratorAwaitReturn` (27.6.3.9)
/// when it is not yet started or already completed. So a `.return()` settles one
/// microtask after a `.next()` or `.throw()` issued in its place would, and the
/// `finally` it unwinds through runs a tick later too. Skipping that tick lets a
/// `.return()` overtake the reactions of the `.next()` it followed.
fn start_async_gen_req(gen: Value, sid: u32, req: GenReq) {
    if matches!(req, GenReq::Return(_)) {
        with_host(|h| {
            h.queue_micro_native(Box::new(move || {
                resume_async_gen_req(gen, sid, req);
                Ok(())
            }))
        });
        return;
    }
    resume_async_gen_req(gen, sid, req);
}

/// Deliver a queued completion to the body and settle its step promise.
fn resume_async_gen_req(gen: Value, sid: u32, req: GenReq) {
    let step = match req {
        GenReq::Next(v) => gen_resume(&gen, v),
        GenReq::Return(v) => gen_return(&gen, v),
        GenReq::Throw(e) => gen_throw(&gen, e),
    };
    settle_async_gen_step(gen, sid, step);
}

/// One request has settled: release the body and start the next queued request.
fn finish_async_gen_step(gen: Value, id: u32) {
    with_host(|h| h.generators[id as usize].running = false);
    pump_async_gen(gen, id);
}

/// Whether `v` is an `async function*` object (its `.next()` yields promises).
pub fn is_async_generator(v: &Value) -> bool {
    let id = match with_host(|h| match h.get(v) {
        Some(JsObj::Generator { id }) => Some(*id),
        _ => None,
    }) {
        Some(id) => id,
        None => return false,
    };
    with_host(|h| h.generators[id as usize].async_gen)
}

/// A `{ value, done }` iterator-result object.
fn iter_record(value: Value, done: bool) -> Value {
    with_host(|h| {
        let mut m = IndexMap::new();
        m.insert("value".to_string(), value);
        m.insert("done".to_string(), Value::Bool(done));
        h.new_object(m)
    })
}

/// Resume a request that was suspended on an internal `await` (always a normal
/// completion — the awaited promise's outcome rides in `packet`).
fn drive_async_gen(gen: Value, sid: u32, packet: Value) {
    let step = gen_resume(&gen, packet);
    settle_async_gen_step(gen, sid, step);
}

/// Turn one body resumption into a settled step promise: transparently re-drive
/// internal `await` suspensions, and settle on the first REAL yield or on the
/// body's completion. Shared by the initial resume of a queued request and by
/// every await-resumption of it.
fn settle_async_gen_step(gen: Value, sid: u32, step: Result<GenStep, String>) {
    with_host(|h| h.promises[sid as usize].await_pos = AWAIT_POS.with(|p| p.replace(0)));
    let id = match with_host(|h| match h.get(&gen) {
        Some(JsObj::Generator { id }) => Some(*id),
        _ => None,
    }) {
        Some(id) => id,
        None => return,
    };
    match step {
        Ok(GenStep::Yield(v)) => match await_marker(&v) {
            Some(awaited) => {
                // An internal `await`: settle it, then resume the body. The
                // request stays in flight across the suspension.
                let ap = promise_of(&awaited);
                let aid = with_host(|h| h.promise_id(&ap).unwrap());
                subscribe_native(
                    aid,
                    Box::new(move |state, val| {
                        let tag = if state == PromiseState::Rejected {
                            1.0
                        } else {
                            0.0
                        };
                        let packet = with_host(|h| h.new_array(vec![Value::Float(tag), val]));
                        drive_async_gen(gen.clone(), sid, packet);
                        Ok(())
                    }),
                );
            }
            // ECMA-262 27.6.3.8 AsyncGeneratorYield step 5: the yielded value is
            // AWAITED before the step promise settles, so `yield somePromise`
            // hands the consumer the RESOLVED value (and costs its microtask).
            None => {
                let yp = promise_of(&v);
                let yid = with_host(|h| h.promise_id(&yp).unwrap());
                subscribe_native(
                    yid,
                    Box::new(move |state, val| {
                        if state == PromiseState::Rejected {
                            reject_promise_val(sid, val);
                        } else {
                            resolve_promise_val(sid, iter_record(val, false));
                        }
                        finish_async_gen_step(gen.clone(), id);
                        Ok(())
                    }),
                );
            }
        },
        Ok(GenStep::Done(v)) => {
            resolve_promise_val(sid, iter_record(v, true));
            finish_async_gen_step(gen, id);
        }
        Err(e) => {
            let ev = take_exc_or_error(&e);
            reject_promise_val(sid, ev);
            finish_async_gen_step(gen, id);
        }
    }
}

/// A promise for `v`: `v` itself if it is already a promise, else a promise
/// resolved with `v`.
pub fn promise_of(v: &Value) -> Value {
    if with_host(|h| h.promise_id(v)).is_some() {
        return v.clone();
    }
    let p = with_host(|h| h.new_promise());
    let id = with_host(|h| h.promise_id(&p).unwrap());
    resolve_promise_val(id, v.clone());
    p
}

/// Register a native reaction on promise `id` (schedules immediately if already
/// settled).
pub fn subscribe_native(id: u32, f: Box<dyn FnOnce(PromiseState, Value) -> Result<(), String>>) {
    // The continuation (`await` resumption above all) runs in the async context
    // frame it was registered in, not the settling code's.
    let frame = with_host(|h| h.async_frame.clone());
    let f: Box<dyn FnOnce(PromiseState, Value) -> Result<(), String>> =
        Box::new(move |s, v| in_frame(frame, || f(s, v)));
    // A native continuation (`await`, promise adoption, `for await`) observes a
    // rejection exactly as a `.catch` does, so it is not "unhandled".
    with_host(|h| h.promise_mark_handled(id));
    let state = with_host(|h| h.promise_state(id));
    if state == PromiseState::Pending {
        with_host(|h| h.add_reaction(id, PromiseReaction::Native(f)));
    } else {
        let val = with_host(|h| h.promise_value(id));
        with_host(|h| h.queue_micro_native(Box::new(move || f(state, val))));
    }
}

/// The Promise "resolve" operation: adopt `value`'s state if it is a promise,
/// else fulfill with it.
pub fn resolve_promise_val(id: u32, value: Value) {
    if with_host(|h| h.promise_state(id)) != PromiseState::Pending {
        return;
    }
    if let Some(vid) = with_host(|h| h.promise_id(&value)) {
        if vid == id {
            // Resolving a promise with itself → reject with a TypeError.
            let e = with_host(|h| {
                crate::builtins::synth_error(h, "TypeError: Chaining cycle detected")
            });
            reject_promise_val(id, e);
            return;
        }
        // A native promise is still a thenable, so the spec routes it through
        // `NewPromiseResolveThenableJob` too — one microtask before the adoption
        // is even registered. (`await` does NOT pay this: V8's await optimization
        // subscribes to a native promise directly, which `await_value` mirrors.)
        with_host(|h| {
            h.queue_micro_native(Box::new(move || {
                subscribe_native(
                    vid,
                    Box::new(move |state, val| {
                        with_host(|h| h.settle_promise(id, state, val.clone()));
                        schedule_reactions(id);
                        Ok(())
                    }),
                );
                Ok(())
            }))
        });
        return;
    }
    // ECMA-262 27.2.1.3.2: any OBJECT carrying a callable `then` is assimilated
    // through a dedicated job — the promise adopts what `then` reports, it is
    // never fulfilled WITH the thenable itself.
    if let Some(then) = thenable_then(&value) {
        with_host(|h| {
            h.queue_micro_native(Box::new(move || resolve_thenable_job(id, value, then)))
        });
        return;
    }
    with_host(|h| h.settle_promise(id, PromiseState::Fulfilled, value));
    schedule_reactions(id);
}

/// `value.then` if `value` is an object with a callable `then` — the test that
/// makes a value a *thenable*. Primitives (and objects without one) are `None`.
fn thenable_then(value: &Value) -> Option<Value> {
    // A PROXY is not a plain object and supplies `then` through its `get` trap,
    // so both tests below missed it: `Promise.resolve(proxyThenable)` fulfilled
    // WITH the proxy instead of adopting it.
    if with_host(|h| h.kind_of(value)) == Some(ObjKind::Proxy) {
        return protocol_lookup(value, "then")
            .ok()
            .flatten()
            .filter(|f| with_host(|h| is_callable(h, f)));
    }
    if !with_host(|h| matches!(h.get(value), Some(JsObj::Object(_)))) {
        return None;
    }
    let then = with_host(|h| lookup_chain(h, value, "then"))?;
    with_host(|h| is_callable(h, &then)).then_some(then)
}

/// `NewPromiseResolveThenableJob`: hand the thenable this promise's own resolve /
/// reject continuations and let it settle us. A throw out of `then` rejects.
fn resolve_thenable_job(id: u32, thenable: Value, then: Value) -> Result<(), String> {
    let res = with_host(|h| h.alloc(JsObj::Builtin(format!("@@presolve:{id}"))));
    let rej = with_host(|h| h.alloc(JsObj::Builtin(format!("@@preject:{id}"))));
    if let Err(e) = invoke(&then, vec![res, rej], Some(thenable)) {
        let ev = take_exc_or_error(&e);
        reject_promise_val(id, ev);
    }
    Ok(())
}

pub fn reject_promise_val(id: u32, value: Value) {
    if with_host(|h| h.promise_state(id)) != PromiseState::Pending {
        return;
    }
    with_host(|h| {
        h.settle_promise(id, PromiseState::Rejected, value);
        h.pending_rejections.push(id);
    });
    schedule_reactions(id);
}

/// Report every promise that settled rejected since the last checkpoint and
/// still has no handler. Node's default is `--unhandled-rejections=throw`: the
/// rejection becomes an uncaught exception (stderr + exit 1) unless a
/// `process.on('unhandledRejection')` listener takes it.
fn check_unhandled_rejections() -> Result<(), String> {
    loop {
        let ids: Vec<u32> = with_host(|h| std::mem::take(&mut h.pending_rejections));
        if ids.is_empty() {
            return Ok(());
        }
        for id in ids {
            let unhandled = with_host(|h| {
                h.promise_state(id) == PromiseState::Rejected && !h.promises[id as usize].handled
            });
            if !unhandled {
                continue;
            }
            // Report each promise at most once, however many checkpoints pass.
            with_host(|h| h.promise_mark_handled(id));
            let val = with_host(|h| h.promise_value(id));
            let listeners = with_host(|h| h.take_process_listeners("unhandledRejection"));
            if listeners.is_empty() {
                // Node's default `--unhandled-rejections=throw` raises it as an
                // uncaught exception with origin `unhandledRejection`, so an
                // `uncaughtException` listener can still take it.
                if with_host(|h| {
                    h.has_process_listeners("uncaughtException")
                        || h.has_process_listeners("uncaughtExceptionMonitor")
                }) {
                    let err = unhandled_rejection_error(&val)?;
                    if deliver_uncaught(&err, "unhandledRejection")? {
                        continue;
                    }
                }
                let msg = with_host(|h| crate::builtins::error_string(h, &val));
                with_host(|h| {
                    h.exc = Some(val);
                    h.fatal_from_promise = true;
                });
                return Err(msg);
            }
            let promise = with_host(|h| h.alloc(JsObj::Promise { id }));
            for f in listeners {
                invoke(&f, vec![val.clone(), promise.clone()], None)?;
            }
        }
    }
}

/// What an unhandled rejection is raised as: the reason itself when it is an
/// `Error`, else node's `UnhandledPromiseRejection` wrapper — an `Error` whose
/// message quotes the inspected reason, with own enumerable `code` and `name`.
fn unhandled_rejection_error(reason: &Value) -> Result<Value, String> {
    let error_ctor = crate::builtins::global_binding("Error").unwrap_or(Value::Undef);
    if instance_of(reason, &error_ctor).unwrap_or(false) {
        return Ok(reason.clone());
    }
    Ok(with_host(|h| {
        let shown = h.inspect(reason);
        let msg = format!(
            "Error: This error originated either by throwing inside of an async function \
             without a catch block, or by rejecting a promise which was not handled with \
             .catch(). The promise rejected with the reason \"{shown}\"."
        );
        let err = crate::builtins::synth_error(h, &msg);
        let code = h.new_str("ERR_UNHANDLED_REJECTION");
        let name = h.new_str("UnhandledPromiseRejection");
        if let Some(JsObj::Object(p)) = h.get_mut(&err) {
            p.insert("code".into(), code);
            p.insert("name".into(), name);
        }
        err
    }))
}

/// Drain a settled promise's reactions into microtasks.
fn schedule_reactions(id: u32) {
    let reactions = with_host(|h| h.take_reactions(id));
    let state = with_host(|h| h.promise_state(id));
    let value = with_host(|h| h.promise_value(id));
    for r in reactions {
        let value = value.clone();
        match r {
            PromiseReaction::Native(f) => {
                with_host(|h| h.queue_micro_native(Box::new(move || f(state, value))));
            }
            PromiseReaction::Js {
                on_ful,
                on_rej,
                result,
                frame,
            } => {
                with_host(|h| {
                    h.queue_micro_native(Box::new(move || {
                        in_frame(frame, || {
                            run_js_reaction(state, value, on_ful, on_rej, result)
                        })
                    }))
                });
            }
        }
    }
}

/// Run a `.then` reaction: call the appropriate handler and settle the result
/// promise with its outcome (or pass through if there is no handler).
fn run_js_reaction(
    state: PromiseState,
    value: Value,
    on_ful: Value,
    on_rej: Value,
    result: Value,
) -> Result<(), String> {
    let rid = match with_host(|h| h.promise_id(&result)) {
        Some(i) => i,
        None => return Ok(()),
    };
    let handler = if state == PromiseState::Rejected {
        on_rej
    } else {
        on_ful
    };
    if with_host(|h| is_callable(h, &handler)) {
        match invoke(&handler, vec![value], None) {
            Ok(r) => resolve_promise_val(rid, r),
            Err(e) => reject_promise_val(rid, take_exc_or_error(&e)),
        }
    } else if state == PromiseState::Rejected {
        reject_promise_val(rid, value);
    } else {
        resolve_promise_val(rid, value);
    }
    Ok(())
}

/// The JS value of a just-caught error: the live `exc` (a real thrown value) or a
/// synthesized `Error` from the internal message.
pub fn take_exc_or_error(e: &str) -> Value {
    with_host(|h| {
        h.error.take();
        h.exc
            .take()
            .unwrap_or_else(|| crate::builtins::synth_error(h, e))
    })
}

/// Register a user `.then` reaction (JS handlers + result promise).
pub fn promise_then(p: &Value, on_ful: Value, on_rej: Value) -> Value {
    let id = match with_host(|h| h.promise_id(p)) {
        Some(i) => i,
        None => return Value::Undef,
    };
    with_host(|h| h.promise_mark_handled(id));
    // The result is built with the RECEIVER's species, so a subclass promise
    // stays a subclass promise through a `.then` chain.
    let result = match crate::builtins::promise_species_from(p) {
        Ok(Some(sp)) => sp,
        _ => with_host(|h| h.new_promise()),
    };
    let reaction = PromiseReaction::Js {
        on_ful,
        on_rej,
        result: result.clone(),
        frame: with_host(|h| h.async_frame.clone()),
    };
    let state = with_host(|h| h.promise_state(id));
    if state == PromiseState::Pending {
        with_host(|h| h.add_reaction(id, reaction));
    } else {
        let value = with_host(|h| h.promise_value(id));
        if let PromiseReaction::Js {
            on_ful,
            on_rej,
            result,
            frame,
        } = reaction
        {
            with_host(|h| {
                h.queue_micro_native(Box::new(move || {
                    in_frame(frame, || {
                        run_js_reaction(state, value, on_ful, on_rej, result)
                    })
                }))
            });
        }
    }
    result
}

/// The ReferenceError for touching `this` in a derived constructor before
/// `super()` — or returning from one without calling it.
pub fn this_before_super_error() -> String {
    "ReferenceError: Must call super constructor in derived class before accessing 'this' or returning from derived constructor".to_string()
}

/// The intrinsic a builtin name denotes. Two property paths that the spec
/// defines as the SAME function object compare `===`: `Number.parseInt` is
/// `%parseInt%` (21.1.2.13) and `Number.parseFloat` is `%parseFloat%`
/// (21.1.2.12), so `Number.parseInt === parseInt` is `true`.
///
/// A prototype ALIAS is the same: `String.prototype.trimLeft` IS `trimStart`,
/// `Set.prototype.keys` IS `values`, `Date.prototype.toGMTString` IS
/// `toUTCString`, and each `[Symbol.iterator]` the spec defines as an existing
/// method (`Array.prototype[@@iterator]` is `values`) is that method. The
/// generated arity table already records each alias by the name of the function
/// it aliases, so an `@proto:` key whose table name is a plain identifier other
/// than its own last segment resolves to that sibling. A table name in brackets
/// (`[Symbol.iterator]`) is a function of its own, not an alias.
fn builtin_identity(name: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    match name {
        "Number.parseInt" => return Cow::Borrowed("parseInt"),
        "Number.parseFloat" => return Cow::Borrowed("parseFloat"),
        _ => {}
    }
    if let Some((ctor, member)) = name
        .strip_prefix("@proto:")
        .and_then(|rest| rest.rsplit_once(':'))
    {
        if let Some((aliased, _)) = crate::builtins::builtin_meta(name) {
            if aliased != member && !aliased.starts_with('[') {
                return Cow::Owned(format!("@proto:{ctor}:{aliased}"));
            }
        }
    }
    Cow::Borrowed(name)
}
