# node-js — known gaps and unimplemented behavior

## Node core-module coverage
Implemented natively (verified vs node v26): `assert`(+`/strict`), `buffer`,
`child_process` (exec/spawnSync/execSync; `spawn` is sync-backed — the child
runs to completion inside the call, then its events and output are delivered
asynchronously — not a live streaming ChildProcess), `console`, `crypto`, `dns` (lookup/resolve
via std), `diagnostics_channel`, `events`, `fs`, `http`, `net`, `os`, `path`
(+`/posix` +`/win32` — both flavors are a faithful port of Node's `lib/path.js`,
differentially verified against the reference over a generated cross-product of
every method × posix/win32), `perf_hooks`, `process`, `punycode`,
`querystring`, `stream` and `zlib` (node's own `lib/` files, embedded under
`src/stdlib/nodelib/`; `zlib`'s ZIP archive API is left out),
`string_decoder`, `timers`(+`/promises`), `tty`, `url` (both the WHATWG `URL`
and the legacy `parse`/`format` API — the latter a faithful port of Node's
`Url.prototype.parse`/`.format`, differentially verified against the reference
over a generated cross-product of inputs × `parseQueryString` ×
`slashesDenoteHost`, dumping every `Url` field),
`util`(+`/types`), `v8`
(serialize = JSON, not V8 binary; heap stats are a shim), `async_hooks`
(AsyncLocalStorage follows async work through async context frames; hooks are no-ops).

`process.emitWarning` delivers on the next tick, as node's does: it writes to
stderr in Node's format (`(node:PID) [CODE] Name: message`, plus the one-time
`(Use \`node --trace-… ...\`)` hint) and then emits `process`'s `warning` event
with the warning `Error` (an `Error` argument is passed through as itself).
`url.parse` emits `DEP0169` through it, and an `EventEmitter` past its
`setMaxListeners` cap emits `MaxListenersExceededWarning` once per event.

`--no-warnings` and `--no-deprecation` behave as in Node (the warning is
suppressed entirely). `--trace-warnings` / `--trace-deprecation` are ACCEPTED
and suppress the one-time hint, but do not add the creation stack Node prints
under them — node-js keeps no allocation-site stack for a warning:

| command | node v26.7.0 | node-js |
| --- | --- | --- |
| `--trace-warnings -e 'process.emitWarning("m")'` | `(node:N) Warning: m` then a stack | `(node:N) Warning: m`, no stack |

Known-but-UNIMPLEMENTED: `inspector` and `wasi`. `require()` returns a namespace
so import-then-conditional code loads, and calling a method throws
`Error: <mod>.<method> is not implemented in node-js` — honest, never a silent
fake. Verified: `require("inspector").url()` and `require("wasi").WASI()` each
throw exactly that.

**This list used to name thirteen modules. Eleven of them are implemented and
the entry was simply never retired** — a doc-only staleness, found by running
every module in it. Each was checked against the reference, not merely
required:

| module | evidence it is implemented |
| --- | --- |
| `tls` | `tls.getCiphers().length > 0` is `true` on both; the namespace carries 9 real members |
| `https` | `https.get("https://example.com", …)` reports `status 200` on both |
| `http2` | server side works (`createSecureServer` validates `key`/`cert`); only `http2.connect` (the CLIENT) throws |
| `worker_threads` | real OS threads — a `new Worker(__filename, {workerData})` round trip is byte-identical to node |
| `cluster` | `cluster.fork()` really forks; primary and worker both run |
| `dgram` | real UDP — bind, send to self, receive `message` works on both |
| `trace_events` | `createTracing({categories})` + `enable`/`getEnabled` match node exactly |
| `domain` | `d.run()` executes and `on('error')` catches a thrown error |
| `repl` | `repl.start({input, output})` returns a server object on both |
| `readline` | `createInterface({input, output})` returns an interface on both |
| `dns/promises` | full 21-member API; `lookup("localhost")` matches node. The old "(use `require('dns').promises`)" workaround is obsolete |

The uniform `<mod>.<method> is not implemented in node-js` message applies to
`inspector` and `wasi` only. The implemented modules raise their own errors for
bad arguments (`tls.createServer()` → `TypeError: tls.createServer requires an
options object with 'key' and 'cert'`), which is Node-shaped behavior rather
than a stand-in.

`vm` is NOT in that list — it is implemented (`src/stdlib/vm.rs`), because the
engine has a real runtime source evaluator. `runInThisContext`, `Script`,
`compileFunction` and `runInNewContext` all compile and run genuine source; what
`vm` does NOT provide is context ISOLATION, since there is only one global heap.
That limitation is stated in the module's own docs and is not the same thing as
being unimplemented.

One ECMAScript global is absent entirely, and references as `ReferenceError`
rather than pretending:

- **`Intl`.** Needs ICU (locale-aware number/date/collation data). There is no
  honest subset: a `Intl.NumberFormat` that only handles `en-US` would give
  wrong answers for every other locale instead of an error.

`Proxy` is implemented — see "Proxy" below for the shape and the two divergences
that remain.

`async_hooks.AsyncResource` carries a real id graph. Each `new AsyncResource()`
takes the next monotonically increasing `asyncId` (from 2 — Node reserves 1 for
the root context) and records the creating context as its `triggerAsyncId`;
`runInAsyncScope` installs that pair as the current execution context for the
duration of the call, so `executionAsyncId()` inside reports the resource and a
resource constructed there inherits it as its parent. Nesting builds a real
parent chain. `bind` (instance and static) returns the function bound to its
`thisArg` and to the async context frame the resource was made in (where
`runInAsyncScope` also runs), and `emitDestroy()` returns `this` without
destroying anything.

The graph covers ONLY resources this module creates. node-js does not instrument
timers, promises or sockets, so `executionAsyncId()` inside a `setTimeout`/
`.then` callback reports the root context (1), not a per-callback id, and
`createHook` callbacks still never fire.

## Array holes: what is and is not modelled

An ELIDED array element (`[1,,3]`, `new Array(5)`, `delete arr[i]`, an index
written past the end, a `length` grow) is tracked as a real hole, not as a
stored `undefined`. The marker is deliberately NOT a `Value` variant: a sentinel
would have to be mapped back to `undefined` at every element read, and one
missed read would leak an un-nameable value into user code. Instead the elision
set is a side table on the host keyed by heap index (`JsHost::array_holes`), and
the element vector still holds an ordinary `Value::Undef` at a hole — so there
is no sentinel that CAN leak, and a code path that has not been taught about
holes degrades to the plain `undefined` reading rather than to something
unrepresentable.

Modelled and verified against node v26.7.0: `in`, `Object.keys`/`values`/
`entries`/`assign`/`getOwnPropertyNames`/`getOwnPropertyDescriptor`,
`hasOwnProperty`, `propertyIsEnumerable`, `for…in`, object spread, `length`
after a `delete`, `structuredClone`, the `<N empty items>` `util.inspect`
rendering at every nesting depth, the `HasProperty`-spec'd iteration methods
that SKIP a hole (`forEach`/`map`/`filter`/`some`/`every`/`reduce`/
`reduceRight`/`flat`/`flatMap`/`indexOf`/`lastIndexOf`/`sort`) versus the
`Get`-spec'd ones that see the `undefined` it reads back as (`for…of`, spread,
`join`, `includes`, `find`, `Array.from`, `entries`), and hole tracking through
`push`/`pop`/`shift`/`unshift`/`reverse`/`fill`/`copyWithin`/`splice`/`slice`/
`concat`/`map` and the change-by-copy methods.

An array-LIKE receiver taken through `Array.prototype.<m>.call` is holed by the
same rule: an index the object does not own is an elided element of the
temporary the generic path builds (see `array_generic` in `src/builtins.rs`).

## Promise resolution, async iteration and unhandled rejections

- **Thenable assimilation.** Resolving a promise with any object carrying a
  callable `then` adopts it through `NewPromiseResolveThenableJob`
  (ECMA-262 27.2.1.3.2) instead of fulfilling WITH the object — so `new
  Promise(r => r(thenable))`, `Promise.resolve(thenable)`, a `.then` handler
  RETURNING a thenable, and `await thenable` all deliver the settled value. A
  native promise is a thenable too, so `.then`-chaining one costs the same two
  microtask ticks it does in V8; `await` keeps V8's one-tick fast path.
- **`AsyncGeneratorYield` awaits.** `yield v` in an `async function*` awaits `v`
  before the step promise settles, so `yield somePromise` hands the consumer the
  RESOLVED value.
- **`[[AsyncGeneratorQueue]]`.** Overlapping requests on an async generator queue
  and resume the body one at a time, so their results settle in request order.
  `asyncGen.next()` returns a promise (it used to return a bare `{value, done}`
  record, so `it.next().then(...)` threw). `.return()` and `.throw()` enqueue
  too (27.6.3.6 `AsyncGeneratorEnqueue` records a *completion*, not just a sent
  value) — they used to unwind the body on the spot, so a `.return()` issued
  while an earlier `.next()` was suspended on an internal `await` terminated the
  generator underneath it and that `.next()` wrongly reported `{done: true}`;
  an uncaught `.throw(e)` also threw synchronously instead of rejecting the
  promise it returned. A `.return()` costs one extra microtask: its value is
  Awaited before the body sees it, via `AsyncGeneratorUnwrapYieldResumption`
  (27.6.3.7) at a `yield` and `AsyncGeneratorAwaitReturn` (27.6.3.9) otherwise.
  `.next()` and `.throw()` resume inline.
- **Unhandled rejections are fatal**, matching Node's default
  `--unhandled-rejections=throw`: at each microtask checkpoint a promise that
  settled rejected with no handler is reported on stderr and the process exits
  non-zero. `process.on('unhandledRejection', fn)` intercepts it —
  `process.on`/`once`/`off`/`removeListener`/`removeAllListeners`/`listeners`/
  `emit` keep a real listener table instead of discarding registrations. (`once`
  was in that list while behaving exactly like `on` — the listener fired on
  every emit and stayed registered. It deregisters before running now.)

## Abrupt completions (`break` / `continue` / `return` / `throw`)

A `try`/`catch`/`finally` body runs as its own chunk, so a jump leaving it
travels as a signal that the instruction after the `TRY` re-dispatches. Three
things that got wrong are now right, and are pinned by `tests/es_parity.rs` plus
the fuzzer's `unwind` mode:

- A `finally` that completes abruptly (`return`/`break`/`continue`) REPLACES the
  try/catch block's completion, discarding a pending exception (14.15.3).
- `break` and `continue` resolve their targets INDEPENDENTLY: a `switch` (or a
  labeled block) catches `break` but not `continue`. Requiring both to exist in
  the same chunk made a `break` out of a `try` inside a loop-free `switch` fall
  through to "propagate outward", silently halting the program.
- The signal's landing pad now closes the block scopes and for-of/for-in
  iterators it jumps past, which the compiler-resolved `break`/`continue` always
  did. A leaked scope left the frame standing in a dead child env, so the NEXT
  `let`/`const` at that level bound somewhere later closures could not see
  (`for (let i…) { let z = i; try { break; } finally {} } const f = 1;
  function g() { return f; }` threw `ReferenceError: f is not defined`).
- A coroutine body's own frame is now marked, so a top-level `let`/`var` inside
  an `async` function or generator is a LOCAL. It used to be declared as a
  global (the module frame was identified by frame COUNT, and a coroutine's
  swapped-in context holds exactly one frame), so two interleaved activations of
  the same async function shared one binding.

## Runtime source evaluation (`new Function`, `eval`, `vm`)

Source compiled at runtime goes through ONE evaluator, `crate::eval_in_global_scope`
(`compile_completion` → `load_merged` → `host::run_chunk_in_global_scope`). Its
callers are the CommonJS module wrapper, `vm.runInThisContext`/`Script`/
`compileFunction`, `new Function`/`Function(...)`, and the internal JS factories
(`util.promisify`, `stream/promises`, `stream/consumers`, `performance.timerify`,
`module.builtinModules`).

`new Function(p…, body)` reproduces V8's synthesized source exactly — measured on
node v26.7.0, `new Function('a','b','return a+b').toString()` is
`"function anonymous(a,b\n) {\nreturn a+b\n}"` with `.name === 'anonymous'`,
while `vm.compileFunction('return a+b', ['a','b']).toString()` is
`"function (a, b) {\nreturn a+b\n}"` with `.name === ''`. That text is retained
per function, so `Function.prototype.toString` reports it. Every other
function reports its own source text: the lexer records each token's byte
range, the parser keeps the span of every function, method, accessor, arrow
and class, and a `FuncDef` slices that span out of the script it was loaded
from. A program with no retained text (an AOT image, or a file whose
`rust { }` blocks were desugared before lexing) still renders
`function <name>() { [code] }`.

`eval` distinguishes the two call forms the spec distinguishes. A DIRECT eval —
the literal `eval(...)` form, which is the only one reaching `host::call_named` —
evaluates in the caller's scope; `(0, eval)(src)`, `const e = eval; e(src)` and
every other value-call form is an INDIRECT eval and evaluates in the global
scope. A user binding named `eval` shadows the intrinsic and wins.

Two limits remain. `this` inside a dynamic function is `undefined` rather than
`globalThis` — that is the general sloppy-mode `this` gap below, not specific to
dynamic code. And `vm`'s contexts are not isolated (see `src/stdlib/vm.rs`).

## Native constructors: real prototypes and ES5 subclassing

A native stdlib constructor (`StringDecoder`, `Sign`, `URLSearchParams`, …) has a
real `.prototype` object, built on first read from the same
`stdlib::instance_method_lists` table a method *read* consults, so the prototype
cannot advertise a name the dispatcher does not implement. `Ctor.prototype` used
to read `undefined` for everything outside the hand-written `is_builtin_ctor`
list.

`NativeCtor.call(obj, …)` — ES5 "constructor stealing" — initializes `obj`
instead of returning a fresh instance, but ONLY when `obj` already inherits from
that constructor's prototype. Without that guard `Date.call(x)` and
`Buffer.call(x)`, which in JS ignore `this`, would start mutating `x`.
`EventEmitter.call(obj)` is the exception: node initializes any object with it.

`Buffer.poolSize` (65536) is a DATA property rather than a method and was
missing from both tables, so it read `undefined`; it is served from
`stdlib::constant` now.

`Buffer.copyBytesFrom` is the one `Buffer` static still missing, and is
deliberately absent from `buffer::STATIC_METHODS` rather than advertised: it
copies a typed array's raw bytes with `offset`/`length` counted in ELEMENTS, and
typed arrays are stored here as a `@@elems` array of numbers, so it needs a
per-kind little-endian serializer for all nine element kinds.

## `process.exit` really exits; `chdir` and `kill` really act

`process.exit([code])` terminates immediately — nothing after the call runs, and
no pending timer, microtask or `nextTick` fires. It used to return `undefined`
and let execution continue, which broke the idiom `if (done) { srv.close();
process.exit(0); }`: Node needs no `return` there, so real code does not write
one, and the next statement ran anyway. `process.chdir(dir)` and
`process.kill(pid[, sig])` were no-ops for the same reason and now perform the
real syscall, throwing on failure. `process.setSourceMapsEnabled` stays a no-op,
which is its whole contract here since node-js emits no source maps.

Signal names map through `libc` constants, not a literal table: numbering
differs between macOS and Linux above `SIGTERM` (`SIGUSR1` is 30 on Darwin, 10
on Linux). `os.constants.signals` still reports the Darwin numbers and is the
remaining literal table.

## FIXED — sloppy-mode `this` in a plain CALL is `globalThis`, not `undefined`

Re-measured at node-js 0.1.14 against node v26.11.1: the repro below now prints
`[ 'object', 'object', 'object' ]` in both, from a file and from `-e`. The
history as it was recorded:

A plain (unbound, non-method) function call binds `this` to `undefined` here; in
sloppy mode Node binds it to `globalThis` and boxes a primitive `this`
(10.2.1.2 `OrdinaryCallBindThis`). Measured on node v26.7.0,
`function f(){ return typeof this } ; [f(), f.call(null), f.call(5)]` is
`['object','object','object']` there and `['undefined','object','number']` here.

Scoped to a CALL. The TOP-LEVEL `this` was `undefined` too and is now correct at
all three entry points — see the FIXED section below.

## FIXED — the temporal dead zone is a poisoned binding, not a missing one

Re-measured at node-js 0.1.14 against node v26.11.1: both halves below now match
(`Cannot access 'd' before initialization`, and `typeof d` in the dead zone
throws), from a file and from `-e`. The history as it was recorded:

A `let`/`const`/`class` binding is created where its declaration runs rather
than where its block is entered, so the dead zone before it is indistinguishable
from a name that was never declared. A plain read throws `ReferenceError` either
way and so looks right, but the two observable halves are wrong:

```js
try { d; let d = 1 } catch (e) { e.message }
// node:    Cannot access 'd' before initialization
// node-js: d is not defined

try { typeof d; let d = 1 } catch (e) { "threw" }
// node:    threw          (typeof does NOT rescue a name in the dead zone)
// node-js: no throw       (typeof reads it as an unbound name -> "undefined")
```

Both follow from the same absence. `typeof` is the sharper one: it is the only
read JS allows of an unresolvable name, and the dead zone is the one case where
it still throws, so treating "not there yet" and "never declared" alike gets it
backwards. Closing this needs what `var` hoisting now does, but per BLOCK and
with a poison rather than `undefined`: the lexical names of a block created on
entry holding a marker, every name read checking for it, and the declaration
overwriting it. The check lands on the by-name read path — which is the path
`slots.rs` exists to keep hot code off, so the cost is bounded — but it is a
representation change to every binding, and it is not free enough to fold into
an unrelated fix.

## FIXED — `var` bindings exist from scope entry, not from their declaration

A `var` used to be created where its declaration ran, so every read above it
threw instead of answering `undefined`, and a bare `var x;` overwrote a binding
that already existed:

```js
function f() { console.log(x); var x = 1 }   // was: ReferenceError: x is not defined
function g(a) { var a; return a }; g(5)      // was: undefined
```

Scope entry now creates them. `compiler::hoist_vars` walks the statements of one
function scope — descending through blocks, loop heads, `switch`, `try`/`catch`/
`finally` and labels, because none of those scopes a `var`, and stopping at a
nested function, which starts a scope of its own — and emits `ops::HOIST_VAR`
per name, destructuring targets included. The op creates the binding as
`undefined` only when it is absent, which is what leaves a parameter standing,
and a bare `var x;` now emits nothing at its own position. It runs before the
function-declaration hoisting so a `function h(){}` overwrites a `var h`, the
order the spec instantiates them in. A slotted local is skipped: its slot already
reads `undefined` before its first write.

## FIXED — strings are indexed by UTF-16 code unit

Strings used to be indexed by code POINT, so every index agreed with node
across the whole BMP and shifted by one for each astral character past it.
They are now indexed by UTF-16 code unit, which is what JS counts. Measured on
node v26.7.0 with `a = "𝒳"`:

| expression | node v26.7.0 | node-js (was) | node-js (now) |
| --- | --- | --- | --- |
| `a.length` | `2` | `1` | `2` |
| `a.charCodeAt(0)` | `55349` | `119987` | `55349` |
| `a.charCodeAt(1)` | `56499` | `NaN` | `56499` |
| `a.codePointAt(0)` | `119987` | `119987` | `119987` |
| `a.split("").length` | `2` | `1` | `2` |
| `"ab𝒳cd".indexOf("c")` | `4` | `3` | `4` |
| `"𝒳".padStart(3, "-")` | `"-𝒳"` | `"--𝒳"` | `"-𝒳"` |
| `String.fromCharCode(0x1D4B3)` | `"\u{D4B3}"` | `"𝒳"` | `"\u{D4B3}"` |
| `/c/.exec("ab𝒳cd").index` | `4` | `3` | `4` |

`String.fromCodePoint` was listed in the builtin name table but had no dispatch
arm, so calling it threw `is not a function`; it is implemented now, including
the `RangeError` on a non-code-point argument.

`src/utf16.rs` is the single UTF-8 ⇄ UTF-16 boundary; `String.prototype`'s
index arms, `s[i]`, `.length`, `padStart`/`padEnd`, and the RegExp
`.index`/`lastIndex` path all translate through it. A `U16Index` newtype keeps
a code-unit index from being passed where the regex engine wants a byte offset.
`[Symbol.iterator]` still iterates code POINTS — that is what the spec says, so
`[..."𝒳"]` is one element even though `"𝒳".length` is 2.

**Remaining boundary — a value containing an unpaired surrogate.** A Rust
`String` cannot hold one (`char` excludes `U+D800..=U+DFFF`), and both
`fusevm::Value::Str` and the host heap's `JsObj::Str` are `String`. An
operation that cuts a surrogate pair in half therefore yields `U+FFFD` where
node yields the lone surrogate:

| expression | node v26.7.0 | node-js |
| --- | --- | --- |
| `console.log("𝒳".charAt(0))` | `ef bf bd` | `ef bf bd` — agrees |
| `"𝒳".charAt(0).length` | `1` | `1` — agrees |
| `"𝒳".charAt(0).charCodeAt(0)` | `55349` | `65533` |
| `JSON.stringify("𝒳".charAt(0))` | `"\ud835"` | `"�"` |
| `"𝒳".slice(0,1) + "𝒳".slice(1,2)` | `"𝒳"` | `"��"` |
| `console.log("𝒳".split(""))` | `[ '\ud835', '\udcb3' ]` | `[ '�', '�' ]` |

Note the first two rows: node itself writes `U+FFFD` when a lone surrogate
reaches stdout (`node -e 'process.stdout.write("𝒳".charAt(0))' | xxd`), and a
lone surrogate and `U+FFFD` are both one code unit, so PRINTING is
byte-identical and every surrounding index still lines up. Only re-inspecting
an extracted half differs. Closing that last gap means replacing `String` with
a WTF-8 buffer inside `fusevm` and all of `src/stdlib`, which the pinned
`fusevm` dependency does not allow.

The UTF-8 arm of `Buffer.byteLength` / `Buffer.from(s)` and `StringDecoder`
across a split multi-byte sequence work in UTF-8 bytes and were never affected.
The rest of the Buffer surface *was*, and this file said otherwise until the
sweep below — see the next section.

## FIXED — Buffer encodings that count code units, and the argument forms that reach them

Three of Node's buffer encodings are defined over the string's UTF-16 CODE
UNITS, not over its UTF-8 bytes, so the UTF-16 sweep above did not finish at
`String.prototype`: `utf16le` (and its `ucs2` spellings) is those units written
little-endian, and `latin1`/`ascii` take the low byte of each unit. `utf16le`
had no arm at all and fell through to UTF-8 — silent corruption rather than an
error — and `latin1` encoded one byte per code POINT. Measured on node v26.7.0:

| expression | node v26.7.0 | node-js (was) | node-js (now) |
| --- | --- | --- | --- |
| `Buffer.byteLength("abc","utf16le")` | `6` | `3` | `6` |
| `Buffer.from("abc","utf16le").toString("hex")` | `610062006300` | `616263` | `610062006300` |
| `Buffer.from("61006200","hex").toString("utf16le")` | `"ab"` | `"a\0b\0"` | `"ab"` |
| `Buffer.from("A\u00ff\u0100\u{1D4B3}","latin1").toString("hex")` | `41ff0035b3` | `41ff00b3` | `41ff0035b3` |
| `[...Buffer.from([65,255,128]).toString("ascii")]` codes | `65,127,0` | `65,255,128` | `65,127,0` |
| `Buffer.from([251,255,190]).toString("base64url")` | `-_--` | `+/++` | `-_--` |
| `Buffer.from("-_-_","base64").toString("hex")` | `fbffbf` | `""` | `fbffbf` |
| `new StringDecoder("ucs2").encoding` | `utf16le` | `ucs2` | `utf16le` |

`base64url` was an alias of `base64` in both directions. Encoding it must use
the URL-safe alphabet with the padding dropped; decoding must accept `-_` under
*either* name, and dropping them produced an EMPTY buffer because an
unrecognized character is skipped rather than rejected.

The argument forms that select an encoding were being ignored outright, so even
the encodings that did work were unreachable through most of the API:

| expression | node v26.7.0 | node-js (was) | node-js (now) |
| --- | --- | --- | --- |
| `Buffer.from("abcdef").toString("utf8",1,3)` | `"bc"` | `"abcdef"` | `"bc"` |
| `Buffer.from("abcdef").indexOf("b",2)` | `-1` | `1` | `-1` |
| `Buffer.from("abcdef").lastIndexOf("b",0)` | `-1` | `1` | `-1` |
| `Buffer.alloc(6,0x2e).write("ZZZZ",1,2)` | `2`, `.ZZ...` | `4`, `.ZZZZ.` | `2`, `.ZZ...` |
| `Buffer.alloc(6).write("ab","hex")` | `1`, `ab0000000000` | `2`, `616200000000` | `1`, `ab0000000000` |
| `Buffer.alloc(4).fill("ff","hex").toString("hex")` | `ffffffff` | `66666666` | `ffffffff` |
| `Buffer.from([1,2,3,4]).swap16().toString("hex")` | `02010403` | `TypeError` | `02010403` |

`write` truncates at a CHARACTER boundary — node reports 2, not 4, for
`Buffer.alloc(4).write('é€')`, dropping the 3-byte `€` whole rather than
half-writing it — and a `write` offset past the end is a `RangeError`, not a
silent no-op. `fill`'s overload resolution is node's own: a STRING in the
`offset` slot is the encoding *and resets the range to the whole buffer*, so
`fill('41','hex',1,3)` fills all of it.

`StringDecoder` now buffers every encoding that has a chunk boundary, not just
UTF-8: UTF-16LE holds an odd trailing byte and a trailing high surrogate, and
base64 holds up to two bytes so it emits whole 3-byte groups
(`AQID`/`BA==`, never `AQI=`/`AwQ=`). Its `encoding` property reports the
canonical name (`ucs2` → `utf16le`, `UTF-8` → `utf8`).

## FIXED — relational comparison and default `sort` order by code unit

The same code-unit/code-point split reaches string ORDER, which the UTF-16
sweep did not cover: 7.2.13 IsLessThan and 23.1.3.30.2 SortCompare both compare
code units, and Rust's `str: Ord` is UTF-8 byte order (code-point order). A
surrogate is `0xD800..0xE000`, so every astral character sorts BELOW every BMP
character from `U+E000` up, and the two orders disagree on exactly those pairs.
Measured on node v26.7.0:

| expression | node v26.7.0 | node-js (was) | node-js (now) |
| --- | --- | --- | --- |
| `"\u{1D4B3}" < "￿"` | `true` | `false` | `true` |
| `["￿","\u{1D4B3}","","a"].sort()` | `a,𝒳,,￿` | `a,,￿,𝒳` | `a,𝒳,,￿` |

`utf16::cmp_units` is that comparison, and both call sites now use it.
`localeCompare` is deliberately NOT routed through it — it is documented as an
ASCII approximation of ICU collation and needs real collation data, not a
different code-unit order.

## FIXED — `escape` / `unescape` and `String.prototype.isWellFormed` / `toWellFormed`

`escape`/`unescape` (Annex B.2.1) were absent, so calling either was a
`ReferenceError`. They are code-UNIT encoders, which is what separates `escape`
from `encodeURIComponent`: `escape("\u{1D4B3}")` is `"%uD835%uDCB3"`, the two
surrogates, where `encodeURIComponent` gives the UTF-8 bytes `%F0%9D%92%B3`.
`unescape` never throws — a `%` that starts no valid escape passes through
(`unescape("%u0041%42%zz%2")` is `"AB%zz%2"`).

`String.prototype.isWellFormed`/`toWellFormed` (ES2024) were absent
(`TypeError: isWellFormed is not a function`). Every string this runtime can
hold is well-formed by construction — a Rust `char` excludes
`U+D800..=U+DFFF` — so `isWellFormed` is `true` and `toWellFormed` is the
identity, both exact for every representable value. The one case node answers
differently is a surrogate half extracted by `charAt`/`slice`, which is already
`U+FFFD` here: the lone-surrogate boundary above, not a separate gap.

## FIXED — `globalThis` is one object, and top-level `this` is bound

`globalThis` used to mint a FRESH object on every read, so it failed the two
things an identity is for: `globalThis === globalThis` was `false`, and
`globalThis.x = 1` was unreadable through the next `globalThis.x`. It is a
singleton on the host now, and `global` is an alias for the same object rather
than a `ReferenceError`.

Top-level `this` was `undefined` at every entry point. Node answers
`module.exports` from a FILE (a CommonJS module) and `globalThis` from `-e` and
from stdin (a Script); all three now agree, so `this.x = 1` at module scope
populates the exports object instead of throwing. Measured on node v26.7.0 with
`console.log(this === globalThis, this === module.exports)`:

| entry point | node v26.7.0 | node-js (was) | node-js (now) |
| --- | --- | --- | --- |
| `node f.js` | `false true` | `false false` | `false true` |
| `node -e` | `true false` | `false false` | `true false` |
| `node -` | `true false` | `false false` | `true false` |

The two tables are joined now: `globalThis.x = 1` creates a bare binding `x`,
`x = 1` with no declaration is readable as `globalThis.x`, and every lazily-bound
builtin (`globalThis.Error`, `globalThis.performance`) reads, describes, and
tests `in` as an own property. `Object.keys(globalThis)` and `for-in` list node's
enumerable builtins first, then script-made globals in creation order; the
CommonJS wrapper's parameters and the compiler's `.`-prefixed temporaries are
never listed (`parity-scripts/objects/15_global_object_keys.js`).

**Remaining:** `navigator` and `sessionStorage` are not bound, so they are
absent from that listing, and `Object.getOwnPropertyNames(globalThis)` reports
only the enumerable globals plus script-made ones rather than node's full
non-enumerable set in V8's order.

## Entry points: `node f.js` vs `node -e` vs `node -` / piped stdin

These are three DIFFERENT entry points, and Node reports different values at
each of them. A harness that only ever exercises one cannot see a regression in
the others, and an expectation captured at the wrong one is measuring something
it did not mean to. The table below is the full observable set, measured on node
v26.7.0; every row marked **agrees** is now pinned by a test.

| observable | `node f.js` | `node -e src` | `node -` / piped | node-js |
| --- | --- | --- | --- | --- |
| `typeof module` / `exports` | `object` | `object` | `object` | agrees |
| `exports === module.exports` | `true` | `true` | `true` | agrees |
| `__filename` | resolved abs path | `[eval]` | `[stdin]` | agrees |
| `__dirname` | its directory | `.` | `.` | agrees |
| `module.id` | `.` | `[eval]` | `[stdin]` | agrees |
| `module.path` | its directory | `.` | `.` | agrees |
| `Object.keys(module)` | `id,path,exports,filename,loaded,children,paths` | same | same | agrees |
| `process.argv[1]` | resolved abs path | *absent* | `-` | agrees |
| `process.execArgv` | runtime flags | flags + `-e` + src | runtime flags | agrees |
| `require.main === module` | `true` | `false` | `false` | **`require.main` absent** |
| top-level `this` | `module.exports` | `globalThis` | `globalThis` | agrees |
| top-level `arguments` | the wrapper's 5 | *undefined* | *undefined* | **undefined at all three** |
| top-level `var x` on `globalThis` | *undefined* (a wrapper local) | *undefined* | `globalThis.x` | agrees |
| `arguments.callee` in a SLOPPY function | the function | same | same | agrees |
| stack frame file | `file:L:C` | `[eval]:L:C` | `[stdin]:L:C` | agrees (see "Uncaught exceptions and stack frames" below) |

A row that used to sit in this table said node-js was **strict at all three**
entry points. That was never true and is removed: with no `'use strict'` the
entry points are SLOPPY, exactly as Node is — an implicit global assignment
succeeds, `012` is a legal octal literal worth 10, duplicate parameter names
are accepted, and a write to a frozen object is silently discarded.

A file that DOES say `'use strict'` is now strict (`examples/strictmode.js`):
the early errors — `delete` of a plain name, a duplicate parameter, binding or
assigning `eval`/`arguments` — and the runtime restrictions — a refused write
throwing, `this` undefined in a plain call, `arguments.callee` and a strict
function's `caller`/`arguments` throwing — all apply, and a DIRECT `eval`
inherits them. The one strict-SHAPED behavior with no directive is
`this === undefined` in a plain call, which is its own gap (see the sloppy-mode
section above) rather than a mode. `with` is rejected, but with a generic parse
error, which is a parser gap and not a strict-mode rejection.

A legacy OCTAL literal, a decimal with a leading zero, and a legacy octal or
`\8`/`\9` string escape are rejected in strict code with node's wording. The
lexer cannot know the mode — it runs over the whole file before the directive
prologue is read — so it records the form on the token and the parser, which
tracks strictness (a `'use strict'` prologue, or a class body), reports it when
it consumes the token.

The remaining rows follow from one thing: node-js runs the entry
source directly rather than through the CommonJS wrapper function.
`module`/`exports`/`__filename`/`__dirname` are
installed as globals per entry point (`module::install_entry_globals`), which
fixes what packages actually read — a UMD header's
`typeof module !== 'undefined' && module.exports` now takes the CommonJS branch
at every entry point instead of the browser branch — but top-level `this`,
`arguments` needs the wrapper itself. See the two sections below for what else
the missing wrapper costs.

A `require`d module gets the same seven-key `module` object — `id`, `path`,
`exports`, `filename`, `loaded`, `children`, `paths`, in that order — where it
used to carry `exports` alone, so `module.id`/`module.filename`/`module.path`
were `undefined` inside every dependency. A required module's `id` IS its
absolute filename; only the entry module's is `.`. `loaded` flips to `true` once
the body returns. Still missing on the loader side: `module.children` is always
empty (populating it needs the loader to thread the REQUIRING module through
`require`, which it does not), and `require.main` and `require.cache` are absent.

`__filename` is the entry script's REALPATH, matching Node's `toRealPath` on the
main module, while `process.argv[1]` keeps the spelling that was passed —
`node link/a.js` through a symlinked directory reports the link in `argv[1]` and
the target in `__filename`. `require.resolve` normalizes the joined path, so
`require('./d.js')`, `require('././d.js')` and `require('../<dir>/d.js')` from
one directory are a single cache entry rather than three. (An earlier wording
here contrasted `'./d.js'` with a BARE `'d.js'`; that is not the same
comparison — a bare specifier is a package lookup in both runtimes and resolves
to neither, `MODULE_NOT_FOUND` on each side.)

Two harnesses in this repo compare against DIFFERENT entry points on purpose:
`parity-scripts/run.sh` runs each corpus case as a script FILE, and
`src/bin/parity_fuzz.rs` runs each generated case through `-e`. The split is
coverage rather than contamination, but for two rounds it also meant NOBODY
measured this table: no generator emitted a bare `this`, `globalThis`,
`arguments` or `require.main`, so "unreachable by both" was mistaken for
"covered by one". Top-level `this` was wrong at all three entry points the whole
time. Both sides are now driven deliberately — the fuzzer's `entry` mode emits
the entry-point-INVARIANT relations plus the `-e`-specific ones, and
`parity-scripts/lang/27_top_level_this.js` carries the FILE answers, which the
fuzzer cannot reach. A case added to either that touches an entry-point-VARIANT
row is still measuring that harness's entry point, not "node".

## `node -e` evaluates a Script, not a CommonJS module

Node wraps a `.js` FILE in the CommonJS wrapper, which makes a top-level `return`
legal; under `-e` it evaluates a Script, where the same `return` is a
`SyntaxError`. node-js accepts a top-level `return` in both, so `node -e
'return'` exits 0 here and 1 in Node.

A FILE's top-level bindings are its wrapper's locals, as in Node: `var mv = 1;
console.log(new Function("return typeof mv")())` prints `undefined` from a file
and `number` under `-e` (`parity-scripts/lang/50_entry_scope_shadowing.js`). One
trace of the shared scope is left: under `-e`, a script-level `var` reads back
`configurable: true` from its property descriptor, where Node says `false`.

`err.stack` names the REAL call chain in V8's format, `file:line:column`
included (see "Uncaught exceptions and stack frames" below), but none of
Node's internal module-loader frames. `console.log(err)` renders the stack followed by any
own property a script added (`Error: x\n    at f { code: 'C' }`), the shape V8
uses — it no longer prints an object literal exposing the internal
`message`/`stack` slots.

`JSON.parse` reproduces V8's full family of failure messages, including the
context-window rule for the default form (the whole input quoted when it is 20
characters or shorter, otherwise a 10-character window either side of the error
elided with `...`), the positional forms, and JSON's number grammar (`01` parses
as `0` and then reports the stray digit, exactly as V8 does). Every case in
`parity-scripts/data/22_json_parse_errors.js` matches byte-for-byte; the count
is whatever that file currently holds and is not restated here, because a number
typed into prose goes stale the first time a case is added.

**Except the ESCAPE family, which is missing and fails OPEN.** V8 raises
`Bad escaped character in JSON at position N` and `Bad Unicode escape in JSON at
position N`; node-js has neither, and the malformed escape is silently accepted
with the character DROPPED — silent corruption rather than a rejection. Measured
on node v26.7.0:

| input | node v26.7.0 | node-js |
| --- | --- | --- |
| `JSON.parse('"\\x"')` | `SyntaxError: Bad escaped character in JSON at position 2` | `""` (parses, character lost) |
| `JSON.parse('"\\a"')` | `SyntaxError: Bad escaped character in JSON at position 2` | `""` |
| `JSON.parse('"\\uZZZZ"')` | `SyntaxError: Bad Unicode escape in JSON at position 3` | `""` |
| `JSON.parse('"\\u12"')` | `SyntaxError: Bad Unicode escape in JSON at position 5` | `SyntaxError: Unterminated string in JSON at position 7 (line 1 column 7)` |

The last row is doubly wrong: the message is the wrong family, and its
`position 7 (line 1 column 7)` breaks V8's own `column = position + 1`
convention. The corpus file has no bad-escape case, which is why this went
unreported while the rest of the family was being pinned.

A `Buffer` is a real `Uint8Array` subclass instance:
`Object.getPrototypeOf(buf) === Buffer.prototype` holds, that prototype is a
genuine object whose own `[[Prototype]]` is `Uint8Array.prototype`, and a
Buffer's own keys are its byte indices (`Object.keys`, `for…in`,
`getOwnPropertyNames`, `hasOwnProperty`, `getOwnPropertyDescriptor`, the `in`
operator and object spread all agree).

The full chain is the one Node has —
`Buffer.prototype → Uint8Array.prototype → %TypedArray%.prototype →
Object.prototype` — with the shared iteration methods on the `%TypedArray%`
intermediate, each element kind carrying its own prototype (so an `Int32Array`
does not claim `Uint8Array.prototype`), and the class side linked too:
`Object.getPrototypeOf(Buffer) === Uint8Array`. Every one of the nine element
kinds is prototype-linked, iterable, and answers `Symbol.toStringTag` with its
own brand. A Buffer inherits the typed-array methods it does not implement
itself (`every`/`some`/`map`/`filter`/`find*`/`reduce*`/`forEach`/`sort`/
`reverse`/`copyWithin`/`join`/`at`/`lastIndexOf`), and a derivation keeps the
receiver's type: `buf.map(f)` is a Buffer, `int32.map(f)` an `Int32Array`.
A byte-taking API reads any typed array as the BYTES it views
(`buffer::view_bytes`), never as its truncated elements: a
`Uint16Array([0x4241])` hashes, decodes, compresses and writes as `41 42`.
`Buffer.from` takes any array-like by element, as node does. The operands
node checks with `isUint8Array` — `Buffer.concat`, `Buffer.compare`,
`buf.compare`, `buf.equals`, a non-number non-string `buf.indexOf` needle —
take only Buffers and Uint8Arrays and reject anything else with
`ERR_INVALID_ARG_TYPE`, and `Buffer.byteLength` reports the VIEW size (12 for three `Int32Array`
elements, not 3). A typed array sorts numerically, unlike `Array`.

Two divergences remain:

1. Node's `Buffer.prototype` methods are *enumerable*, so `for (k in buf)` in
   Node yields the ~100 prototype method names after the byte indices. node-js
   implements a subset of those methods and marks them non-enumerable, so
   `for (k in buf)` yields the indices only. Emitting our shorter list instead
   would advertise methods Node has that node-js does not.
2. **The Buffer pool is modelled for the `buffer` module's own allocators and
   two producers, not for every node API.** `Buffer.from` (string,
   array-like, `toJSON` form), `allocUnsafe`, `concat`, `copyBytesFrom`,
   `fs.readFileSync` and the `zlib` one-shot functions slice the shared pool
   as node's `lib/buffer.js` does (byteOffset, the 65600-byte pool, the
   untransferable pool). Other node producers that use `allocUnsafe`
   internally still return a Buffer with its own memory. Also: node's
   `poolBase` depends on the pool's real address and is 0 here; in node a
   write to a FILE or terminal stdout takes pool space (a pipe does not), and
   here nothing does; an async `zlib` result is allocated when the call is
   made, not when its callback runs.

A builtin namespace (`require('buffer')`, `Buffer`, `fs`, …) enumerates the
members node-js ACTUALLY implements under `for…in` / `Object.keys` — not Node's
full export list. A package that clones a namespace key-by-key therefore gets
the working set rather than an empty object.


## Express (real npm package) — runs, serves HTTP, and parses request bodies
The real `express` — both the **4.x** and **5.x** lines — plus its dependency
tree loads and serves HTTP. Verified end-to-end against `node v26.7.0` with the
same app and the same requests, byte-comparing every response body:
`app.get`/routing/route params/query, `res.send`/`res.json`/`res.status`/
`res.type`, `app.listen`, a 404 fall-through handler, **and** the body parsers —
`express.json()` (object, array, UTF-8, empty, and the malformed-input error
path returning `entity.parse.failed`), `express.urlencoded()`,
`express.text()` and `express.raw()`. All byte-identical on both lines.

Express **5** cleared first, and the blockers were not the ones guessed before
it was tried:

1. **`async_hooks.AsyncResource` did not exist**, so `new AsyncResource(...)`
   threw `is not a constructor` inside `raw-body` and `on-finished`, which both
   wrap their callbacks with it.
2. **Builtin namespaces did not enumerate their members**, so `safer-buffer`'s
   `for (key in Buffer) Safer[key] = Buffer[key]` produced an empty object and
   `iconv-lite` then hit `isBuffer is not a function`.
3. **`String.prototype.indexOf` ignored its `fromIndex`**, so `body-parser`'s
   `parameterCount` never advanced past the first `&` and rejected every
   urlencoded body with `parameters.too.many`.

Express **4** shares almost none of that path and needed four more, each of
which failed earlier than the last:

4. **`new Function` did not exist.** `depd`'s `wrapfunction` builds its
   deprecation wrapper with it and `body-parser` calls that at module load, so
   `require('express')` itself threw `Function is not a constructor` — express 4
   never reached a single line of its own code.
5. **The EventEmitter surface on a request/socket/stream was missing
   `listeners`**, which `unpipe` calls on every `express.json()` request.
6. **`StringDecoder.prototype` read `undefined`**, so `iconv-lite`'s internal
   codec — which adopts that prototype and initializes itself via
   `StringDecoder.call(this, enc)` — threw while building any decoder, i.e. on
   every request with a charset.
7. **`Buffer.allocUnsafeSlow` was missing**, which flipped `safe-buffer` onto its
   legacy `SafeBuffer` wrapper, whose `Buffer(arg, …)` call form then threw. That
   is the `Buffer` express 4's `res.send` uses, so every response died.

`Object.prototype.toString.call(buf)` is `[object Uint8Array]` (and every other
builtin exotic brands correctly), `ArrayBuffer.isView(buf)` is `true`, and
`buf.byteLength`/`byteOffset`/`BYTES_PER_ELEMENT`/`set` exist. A `Buffer` is a
real `Uint8Array` subclass INSTANCE — see the Buffer section above; the earlier
`@@native`-tagged approximation is gone.

The same brand is readable as an ordinary property, not only through
`Object.prototype.toString`: `buf[Symbol.toStringTag]` is `'Uint8Array'`, and
every builtin that carries the symbol in Node reports it (`Map`, `Set`,
`Promise`, the typed arrays, `ArrayBuffer`, `DataView`, `WeakRef`,
`FinalizationRegistry`, `BigInt`, `Symbol`, generators, async/generator
functions, `Math`, `JSON`, `Reflect`, `URL`, `URLSearchParams`, `TextEncoder`,
`TextDecoder`) while the legacy ones that do not (`Array`, `Function`, plain
objects, `Date`, `RegExp`, `Error`) read `undefined`. The brand and the symbol
are computed from one function, so they cannot drift apart.

The end-to-end check for all of this is a live POST, not an assertion about
prototypes: real `express.json()` reads the request body off the socket into a
Buffer, hands it through `raw-body`/`iconv-lite` to `JSON.parse`, and the route
echoes the PARSED OBJECT back. Under `node v26.7.0` and under node-js the same
app answers `{"got":{"a":1,"b":[2,3],"c":"ü"},"keys":["a","b","c"],"isArr":false,
"sum":2}` byte-for-byte, and `/raw` reports `isBuf: true, isU8: true, protoOk:
true` for a body that came off the wire.


node-js is JavaScript lowered to fusevm (bytecode VM + Cranelift JIT), with a
JsHost object heap. It runs a real subset of JavaScript correctly, verified
byte-for-byte against system `node` on the example corpus (`tests/parity.rs`) and
via the differential fuzzer (`parity-fuzz`, 12000+ mixed cases clean against
`node v26.5.0`). This file is the honest list of what is **not** yet covered, so
nobody mistakes a gap for a bug fixed.

The `parity-fuzz` generator deliberately stays within the implemented surface:
its contract is "find real bugs in shipped features," so it does not emit the
constructs below. Each is a genuine gap, not something the harness hides.

## Implemented since the original object-model work (now fuzzed, not gaps)

These were previously listed as unimplemented and are now covered — with
dedicated fuzzer modes (`class`, `generator`, `mapset`, `proto`, `async`,
`bigint`, `regex`) that track the surface:

- **`BigInt`** — the `10n`/`0xffn`/`0o..n`/`0b..n` literal, a heap
  `JsObj::BigInt(num_bigint::BigInt)` with `typeof === "bigint"`. Arithmetic
  `+ - * / % **` (division/`%` truncate toward zero), bitwise `& | ^ << >>`
  (arbitrary width; `>>>` throws as in JS), comparisons (`<`/`>` numeric, `==`
  loose-coerces across Number, `===` false across types). **Mixing a BigInt with
  a Number in arithmetic throws the exact Node `TypeError: Cannot mix BigInt and
  other types, use explicit conversions`;** unary `+` on a BigInt throws;
  `x++`/`x--` stay BigInt (type-preserving). Formatting: `String(10n) === "10"`,
  `console.log(10n)` → `10n`, `(255n).toString(16)`, `JSON.stringify(1n)` throws.
  The `BigInt(x)` constructor + `BigInt.asIntN`/`asUintN`. BigInt is a valid
  Map/Set key.
- **Regular expressions** — `/pat/flags` literals (with the regex-vs-divide
  disambiguation) and `new RegExp(source[, flags])`, backed by the `fancy-regex`
  crate (which wraps Rust `regex` and adds backtracking). `re.test`/`re.exec`
  (with `.index`/capture groups/named `.groups`/
  `lastIndex` under `g`/`y`), and the String methods `match`/`matchAll`/`replace`/
  `replaceAll`(with `$1`/`$&`/`` $` ``/`$'`/`$<name>`/`$$` + function replacers)/
  `split`/`search`. Flags `g`/`i`/`m`/`s`/`u`/`y`/`d`. **`fancy-regex` is NOT a JS
  superset** — the exact supported subset and known divergences are in the
  dedicated section below.
- **Tagged templates** — `` tag`a${x}b` `` calls `tag(strings, ...values)` where
  `strings` is the cooked-quasi array carrying a `.raw` array; `String.raw`.
- **`for await (… of …)`** — async iteration over a `Symbol.asyncIterator`
  object (whose `.next()` returns a promise of `{value,done}`) or, as the sync
  fallback, over any iterable with each yielded value awaited.
- **`generator.return()` / `.throw()` run `finally`** — `.return(v)` and
  `.throw(e)` resume the suspended coroutine with an injected completion so a
  pending `try { … } finally { … }` executes (and a `try/catch` in the body can
  handle a `.throw`). A for-of `break` likewise closes the iterator (runs the
  generator's `finally` / calls a user iterator's `.return()`).
- **`util.inspect` array grouping** — `console.log` of an array with >6 elements
  uses Node's multi-column, right-aligned (for all-numeric/BigInt) grid, a
  faithful port of Node's `groupArrayElements` + single-line/one-per-line
  decision (`breakLength` 80, `compact` 3).

- **ES6 classes** — `class`/`extends`/`super(...)`/`super.method()`, constructor,
  instance + static methods, instance + static fields, `get`/`set` accessors,
  computed method names, private `#fields`/`#methods`, `new.target`, constructor
  object-return, static inheritance down the constructor chain, `class extends
  Error`.
- **Prototype chain** — `[[Prototype]]` delegation for property lookup;
  `Object.getPrototypeOf`/`setPrototypeOf`/`create`; `obj.__proto__` (read + the
  literal `{ __proto__: x }` form); `defineProperty`/`getOwnPropertyDescriptor`.
- **`instanceof`** (walks the chain; structural for builtin `Array`/`Object`/
  `Function`/`Map`/`WeakMap`/`Set`/`WeakSet`/`Promise`), **`in`** and
  **`hasOwnProperty`** respecting the chain.
- **`this` binding** — method calls, `fn.call`/`apply`/`bind`, arrow lexical
  capture, `new` binding, `new.target`.
- **Error hierarchy** — `Error`/`TypeError`/`RangeError`/`SyntaxError`/
  `ReferenceError`/`EvalError`/`URIError` as prototype-linked constructors with
  `.name`/`.message`/`.stack`, correct `instanceof`, throwable + catchable by type.
- **Map / Set / WeakMap / WeakSet** — construction from iterables, `get`/`set`/
  `has`/`delete`/`size`/`clear`, insertion-order iteration, `forEach`,
  `keys`/`values`/`entries`, spread, `for-of`.
- **Symbol** — `Symbol()`, `Symbol.for`/`keyFor`, well-known `Symbol.iterator`,
  symbol-keyed properties, `typeof sym === 'symbol'`.
- **Generators** — `function*`, `yield`, `yield*`, `.next(x)`/`.return()`,
  generator-as-iterable in `for-of` and spread (via `corosensei` stackful
  coroutines on the shared thread-local heap). `yield*` evaluates to the
  delegate's RETURN value and forwards the argument passed to `.next(x)`.
- **Async generators** — an `async function*` is its own async iterator, stepped
  lazily by `for await`. `await` and `yield` share one coroutine yielder, so an
  `await` suspension is tagged and settled by the driver rather than surfacing to
  the consumer; `yield*` inside an async generator uses the async protocol.
- **Iterators** — honoring `Symbol.iterator` in `for-of`/spread for user
  iterables; array/string/Map/Set/generator iterators with `.next()`.
- **Labeled statements** — `outer: for (...) { ... continue outer / break outer }`
  bind `continue`/`break` to the labeled loop target (compiler.rs). Verified
  against `node v26.5.0`: labeled `continue`/`break` retarget the correct loop.
- **Block scoping** — `let`/`const` live in the innermost block (`{ }`, a `switch`
  body, a `try`/`catch`/`finally` body, the catch parameter), while `var` and
  hoisted function declarations bind at function scope. `for`/`for-of`/`for-in`/
  `for await` with a `let`/`const` head create a PER-ITERATION environment, so a
  closure made in one pass captures that pass's value
  (`for (let i = 0; i < 3; i++) fs.push(() => i)` yields `0,1,2`).
- **Non-local control flow out of a `try`** — the host runs a `try`/`catch`/
  `finally` body as its own chunk, so `return`/`break`/`continue` crossing that
  boundary raise a signal that `SIG_UNWIND` re-dispatches after the `TRY` op
  (labeled targets across nested loops included).
- **`AggregateError`** — `new AggregateError(errors, message)` with `.errors`;
  `Promise.any` rejects with one carrying every reason.
- **`Error.prototype.toString`** — `String(err)` / `` `${err}` `` render
  `Name: message` (or just `Name` when the message is empty). An error raised by
  a core module carries Node's `.code` (`ERR_INVALID_ARG_TYPE`, …) and renders
  `Name [CODE]: message`, matching `internal/errors.js` `NodeError.toString`.
- **`-x ** y` is a `SyntaxError`** — the grammar allows only an
  UpdateExpression left of `**`, so `-x ** y` / `typeof x ** y` /
  `await x ** y` (and the BigInt forms) are rejected with Node's exact message
  rather than silently evaluated as `-(x ** y)`; `(-x) ** y`, `-(x ** y)`,
  `x++ ** y` and `++x ** y` all parse. The fuzzer still parenthesizes the base,
  so this is pinned by dedicated tests in `tests/es_parity.rs`.
- **Promises + async/await + event loop** — `new Promise`, `.then`/`.catch`/
  `.finally`, `Promise.resolve`/`reject`/`all`/`allSettled`/`race`/`any`; `async`
  functions/arrows/methods, `await`, rejection-as-throw; a host-driven loop
  draining `process.nextTick` → promise microtasks → timers
  (`setTimeout`/`setInterval`/`setImmediate`, `queueMicrotask`), Node ordering.

## Regular expressions — supported subset and known divergences

node-js translates the JS regex grammar onto `fancy-regex` (`src/regexp.rs`
`translate`) and rejects the rest at RegExp-construction time with the
`SyntaxError` node raises, including node's reason and the `/source/flags`
frame (`Invalid regular expression: /(?i)abc/g: Invalid group`).

**FIXED — the two patterns that were silently mis-executed, and the Annex B
escapes that were over-rejected.** Verified byte-identical against node
v26.10.0:

| pattern | node v26.10.0 | node-js before |
| --- | --- | --- |
| `new RegExp("(?i)abc")` (also `(?x)`, `(?P<n>`, `(?#…)`, `(?>…)`) | `SyntaxError … Invalid group` | compiled with a Rust meaning |
| `/\1(a)/.test("a")`, `/(a)?b\1/.test("b")`, `/\k<n>(?<n>a)/` | `true` — a reference to a group that has not participated matches empty | `false` |
| `/\0/`, `/\052/`, `/\8/`, `/(a)\2/`, `/[\1]/` | valid (NUL, octal, identity) | `SyntaxError` (read as a back reference) |
| `/\cA/`, `/[\c1]/`, `/\c1/` (a literal `\c`) | valid | `SyntaxError: Invalid escape: \c` |
| `/\k<n>/` with no named group | matches `k<n>` | `SyntaxError` |

A reference is emitted as the conditional `(?(N)\N|)` so an unset group
matches empty; a decimal escape is a reference only when it does not exceed
the pattern's total group count, otherwise it is a legacy octal escape. ES2025
modifier groups (`(?i:…)`, `(?-i:…)`) are accepted, with node's `Repeated flag
in flag group` / `Invalid flag group` errors. Under the `u` flag the Annex B
forms are the errors node reports (`Invalid escape`, `Invalid decimal escape`,
`Invalid Unicode escape`, `Invalid named capture referenced`).

**Supported:** character classes (`[a-z]`, `[^0-9]`), the predefined classes
`\d \w \s \D \W \S` and word-boundary `\b`/`\B`, quantifiers (`* + ? {n} {n,}
{n,m}` + lazy `?`), anchors `^ $`, capturing/non-capturing/named groups
(`(...)`, `(?:...)`, `(?<name>...)`), alternation `|`, escapes, `\uXXXX`/`\u{...}`
(translated to Rust `\x{...}`), **backreferences** (`\1`, `\k<name>`) and
**lookahead / lookbehind** (`(?=)`, `(?!)`, `(?<=)`, `(?<!)`) — all provided by
`fancy-regex` 0.18 — and the flags `g` (global), `i` (ignoreCase), `m`
(multiline), `s` (dotAll), `u`, `y` (sticky) and `d` (hasIndices — the match
array carries `.indices`, one `[start, end]` pair per group, with
`.indices.groups` for the named ones), and `v` (unicodeSets: nested classes
and the `--` / `&&` set operators, which the regex layer spells the same way;
`\q{…}` string literals are not supported). An empty class `[]` matches
nothing and `[^]` any character, as in JS.
`test`/`exec`/`match`/`matchAll`/`replace`/`replaceAll`/`split`/`search` and the
`$1`/`$&`/`` $` ``/`$'`/`$<name>`/`$$` replacement patterns + function replacers.

**Rejected (construction throws `SyntaxError`):** any pattern
`fancy-regex` cannot compile is rejected at RegExp-construction time
(`regexp.rs` maps the compile error to a JS `SyntaxError`) rather than silently
mis-executed. Backreferences and lookahead/lookbehind — previously listed here —
are **now supported** (see the Supported list above); verified against
`node v26.5.0`: `/(\w)\1/.test('aa')` → `true`, `/(?<=foo)bar/.test('foobar')`
→ `true`.

**Known behavioral divergences within the supported subset:**

- **Class escapes are JavaScript's, not Unicode's.** `\d \D \w \W \s \S`, `\b`
  and `\B` are translated to explicit ASCII sets (and `\s` to the spec's
  WhiteSpace + LineTerminator list), `.` stops at all four LineTerminators, and
  `^`/`$` under `m` also sit beside `\r`, U+2028 and U+2029. `\b` is spelled
  with lookaround, since the regex layer's own `\b` is Unicode-aware and its
  ASCII form is refused by `fancy-regex`; patterns using it therefore run on
  the backtracking engine.
- **The match alphabet is code points, not code units.** `.index`, `lastIndex`
  and a replace callback's offset are now UTF-16 code-unit offsets and agree
  with node on astral input. What still differs is what a single-character
  pattern MATCHES: `fancy-regex` steps by Unicode scalar, JS (without the `u`
  flag) steps by code unit, so `"ab𝒳cd".match(/./g)` is 6 elements in node —
  the astral character split into its two surrogate halves — and 5 here. This
  is the regex engine's alphabet, a separate axis from string indexing, and it
  runs into the same lone-surrogate boundary documented above.
- **Case-insensitive matching without `u` folds by Unicode simple case
  folding,** where JS uppercases: `/\u212A/i.test("k")` (KELVIN SIGN) is
  `false` in node and `true` here. The `u`/`v` forms agree.
## FIXED — collection access was O(n^2), and the cause was local to node-js

Per-element access to a JS array, object, or `Buffer` used to cost quadratic
time. An earlier revision of this file blamed `fusevm::Value::Array` holding a
by-value `Vec<Value>`. **That attribution was wrong.** node-js never constructs a
`fusevm::Value::Array` at all — its arrays are `JsObj::Array(Vec<Value>)` in its
own heap, reached through a `Value::Obj(u32)` handle (`JsObj` in `src/host.rs`). The
fusevm `Arc`-backed array added in 0.19.0 therefore changed nothing here.

The real cause was four node-js sites that cloned an **entire heap cell just to
read its variant tag**, because `with_host` is a `RefCell` borrow and the code
inside each match arm re-enters the host, so a `&JsObj` borrow could not be held
across the match. `h.get(recv).cloned()` escaped the borrow — and deep-copied the
whole backing `Vec`/`IndexMap`/`String` every time:

| site | cost before |
| --- | --- |
| `get_property` (`src/builtins.rs`) | every property read copied the whole receiver, so `a[i]` and `a.length` were O(len) |
| `set_property` (`src/builtins.rs`) | up to five whole-receiver copies per assignment |
| `call_method` (`src/host.rs`) + `call_type_method` (`src/builtins.rs`) | every `a.push(x)` copied the whole array before dispatching |
| `buffer::byte_get` / `byte_set` (`src/stdlib/buffer.rs`) | one `buf[i]` materialised the whole buffer as a `Vec<u8>`; one `buf[i] = n` wrote every byte back |

The fix is not `Arc`/copy-on-write — JS arrays are mutable and aliased
(`const a=[1]; const b=a; b.push(2)` must be visible through `a`), and the heap
already gives correct aliasing because every handle points at one canonical cell.
The fix is to stop copying in order to *look*: `ObjKind` (`src/host.rs`) and
`JsHost::kind_of` (`src/host.rs`) return the discriminant alone, and `peek`
(`src/builtins.rs`) hands back only the one field an arm needs. `push`/
`unshift` take their return length from the same mutable borrow via `array_len`
(`src/builtins.rs`) instead of copying the array out to count it, and the
Buffer paths read and write the single element in place.

Summing every element of an array of `n` integers (`for-of` plus an indexed
loop), debug build, same machine — and an indexed `Buffer` read plus
`toString('hex')`:

| n | array before | array after | buffer before | buffer after |
| --- | --- | --- | --- | --- |
| 2,000 | 0.35 s | 0.02 s | 0.13 s | 0.03 s |
| 4,000 | 1.36 s | 0.04 s | 0.47 s | 0.05 s |
| 8,000 | 5.36 s | 0.09 s | 1.71 s | 0.11 s |
| 16,000 | 20.72 s | 0.18 s | 6.72 s | 0.22 s |
| 32,000 | 81.93 s | 0.36 s | 26.67 s | 0.45 s |

Both curves were quadratic (4x per doubling) and are now linear (2x per
doubling) — 228x at n=32,000 for arrays, 59x for Buffers. Object property access
was quadratic for the same reason and is linear too.

`express.json()` was never hit by this, and that remains true: `body-parser`
concatenates the socket chunks and hands a STRING to `JSON.parse`, so no
per-element JS loop runs over the body. Real express 5 POSTs of 25 KB → 207 KB
are flat in both builds (0.16–0.18 s before, 0.06–0.07 s after); the improvement
there is general property-access speedup, not a change in body-size scaling.

## FIXED — `sort` was O(n^2), and `undefined` reached the comparator

`Array.prototype.sort` (and `toSorted`, and the typed-array `sort` with a user
comparator) was an insertion sort: `sort_values` in `src/builtins.rs` walked
each element back through its predecessors one swap at a time. Every doubling of
the input quadrupled the work. Sorting 200,000 numbers with a comparator did not
finish inside 120 s; node v26.7.0 sorts the same array in 70 ms.

Release build, same machine (Apple M5 Max), `a.sort((p, q) => p - q)` over a
pseudo-random array:

| n | before | after |
| --- | --- | --- |
| 1,000 | 0.21 s | 0.012 s |
| 2,000 | 0.81 s | 0.022 s |
| 4,000 | 3.39 s | 0.043 s |
| 8,000 | 12.94 s | 0.086 s |
| 16,000 | 51.36 s | 0.179 s |
| 200,000 | did not finish in 120 s | 2.97 s |

4x per doubling before, 2x after. The default (no-comparator) order was
quadratic for the same reason — 0.039 / 0.113 / 0.444 s at n = 2,000 / 4,000 /
8,000 — since both orders went through the same loop.

`sort_values` is now a bottom-up stable merge sort. Bottom-up rather than
recursive because the JS comparator runs on the same native stack. Ties take
from the left run, which preserves the stability the spec requires:
`[{k:1},{k:0},{k:1},{k:0}].sort((x,y)=>x.k-y.k)` keeps the two `k:0` entries in
input order. A comparator result of NaN is not `> 0`, so such a pair keeps its
order too, as `[1,2,3].sort(() => NaN)` does in node.

The rewrite also fixed a semantic divergence the insertion sort had: 23.1.3.30.1
SortIndexedProperties never passes `undefined` to the comparator — it is moved
after every defined value once they are ordered.

| expression | node v26.7.0 | node-js before | node-js now |
| --- | --- | --- | --- |
| `[3,undefined,1].sort((x,y)=>x-y)` | `[1,3,undefined]` | `[3,undefined,1]` | `[1,3,undefined]` |
| comparator calls for that sort | 1 | 2 | 1 |

The typed-array path had its own copy of the insertion sort in
`src/stdlib/typedarray.rs`, with a `<= 0.0` break that turned a NaN comparator
result into a SWAP rather than "keep this order" (23.2.4.1 step 3 reads NaN as
+0). It now converts to `Value::Float`s and calls the same `sort_values`, so
there is one sort in the runtime and one set of semantics.

`tests/es_parity.rs` guards this by COUNTING comparator calls, not by timing:
sorting 4,096 reversed elements must stay under `n * 12` calls. The merge sort
uses 24,576; the insertion sort used 8.4 million. node uses 4,095 — TimSort
detects the reversed run — which is why the bound is a bound and not an equality.

## FIXED — a `String` allocated for every variable read, and a `TRUTHY` call per loop condition

Every identifier in this runtime is a name lookup: the compiler lowers `x` to
`CallBuiltin(GETLOCAL)` with the name as a string constant, and the host walks
the scope chain for it. Two costs on that path were pure waste.

`sval` (`src/builtins.rs`) deep-copied the name out of its `Arc<String>` on
every read, write, and declaration — a heap allocation and a memcpy per variable
access, so several per loop iteration. `sname` clones the `Arc` handle instead.
`JsHost::set_name` (`src/host.rs`) hashed the name twice and allocated a fresh
`String` key to overwrite a binding that was already there; it now writes
through `get_mut`.

`compile_condition` (`src/compiler.rs`) wrapped every `if`/`while`/`for` test in
`CallBuiltin(TRUTHY)` even when the test had just produced a `Value::Bool`.
`yields_bool` skips the call for the relational and equality operators, `in`,
`instanceof`, `delete`, `!`, and the boolean literals — one fewer host
round-trip per condition evaluation, which in a counting loop is one per
iteration. It also places the comparison immediately before the jump that
consumes it, which is what fusevm's block JIT requires of a bool-producing op.

Release build, wall clock, mean of 8 hyperfine runs:

| workload | before | after |
| --- | --- | --- |
| 5M-iteration counting loop | 2400 ms | 1895 ms |
| `fib(27)` | 722 ms | 651 ms |
| 1M `Math.sqrt` / divide | 822 ms | 693 ms |
| 300k array map/filter/sum | 665 ms | 624 ms |
| 200k `Map` set + get | 457 ms | 431 ms |

Not tried again: hashing the scope maps with `FxHash` instead of the default.
It was measured and it is SLOWER — `fib(27)` went 651 ms to 1086 ms and the
counting loop 1895 ms to 2381 ms — so `VarMap` (`src/host.rs`) keeps the default
hasher.

What none of this touched at the time: every one of these programs ran entirely
in the fusevm interpreter. That is settled for the counting loop by the loop
ROTATION below (`node --tiers` now reports `reaches native code true` for it);
the workloads whose bodies still hold a `CallBuiltin` — `Math.sqrt`, `Map.get`,
a callback per element — remain interpreted, because fusevm's tiers decline any
region containing one.

## FIXED — a whole VM, and a copy of the function's bytecode, per call

Every JS call, every `try` block and every generator step runs its chunk through
`host::run_chunk_on`, which built a `fusevm::VM` from scratch each time: three
`Vec` allocations, 70 `register_builtin` writes, an `Arc` for the numeric hook
and the JIT enable. `fib(27)` makes ~400,000 calls, so it built 400,000 VMs to
run a 23-op body.

The caller also had to hand over an OWNED `Chunk`, and `run_user_func_nt` got
there by cloning the whole `FuncDef` — so each call also deep-copied the
function's entire compiled body: `ops`, `constants`, `names`, `lines`,
`sub_entries`, `block_ranges`, `source`, and `sub_chunks` recursively. Running a
`try` cloned its `TryDef` the same way: block, handler and finalizer bytecode,
once per entry, which inside a loop is once per iteration.

Both are now pooled. `VM_POOL` (`src/host.rs`) keys idle VMs by the chunk they
still hold — `func_key(def_id)` for a function body, `try_key(try_id, part)` for
one part of a `try`. A repeated call takes back the VM that already holds that
chunk and hands it straight back to `VM::reset`, which keeps the builtin table,
the hooks and the JIT setting; no bytecode is copied at all. A key's stack grows
to the deepest simultaneous entry into that function and no further, so a
recursion 27 deep holds 27 VMs rather than building 400,000.

`run_user_func_nt` now reads only the light fields of a `FuncDef` (params,
generator/async/arrow flags, name); the chunk is reached exactly once per pooled
VM. `b_try` (`src/builtins.rs`) reads `JsHost::try_shape` — has-handler, catch
parameter name, has-finalizer — instead of cloning three chunks to learn it.

Minimum-of-4 user+sys CPU seconds, release build, same machine. CPU time rather
than wall clock because this machine runs many builds at once and a loaded
wall clock says nothing:

| workload | before | after |
| --- | --- | --- |
| `fib(27)` | 0.94 s | 0.65 s |
| 200k-element `sort` with a comparator | 3.48 s | 2.41 s |
| 300k array `map`/`filter`/sum | 0.81 s | 0.59 s |
| 300k method calls building objects | 1.68 s | 1.34 s |
| 5M-iteration counting loop | 2.51 s | 2.52 s |
| 200k `Map` set + get | 0.58 s | 0.58 s |

Call-heavy work gains 1.25–1.45x; a loop that never calls anything is unchanged,
as expected — it runs one chunk.

## Kept but NOT a speedup — eliding the per-iteration loop scope

`for (let i = …)` re-binds its head per iteration (ForBodyEvaluation's
CreatePerIterationEnvironment) so a closure made in one pass keeps that pass's
value, and `{ … }` opens a scope for its lexical declarations. A profile of a
5M-iteration counting loop put 17% of its samples in `copy_scope` and the
`EnvData` allocate/free traffic beneath it — copies that, with no closure
anywhere in the loop, nothing could observe.

`src/capture.rs` answers "can this subtree hold on to the scope it runs in?"
(a function, a class, or a direct `eval`), and the compiler skips the
per-iteration copy and the block scope when the answer is no. It is CORRECT —
`tests/es_parity.rs` pins the capturing cases against node — but it is not
faster: measured old-vs-new binaries in the same run, 1.01x on the counting
loop, 1.07x on array work, and inside the noise everywhere else. The allocation
it removes is not what the loop spends its time on. It stays because it is the
same question slot-resolved locals have to ask (pythonrs asks it as
`fn_slots_allowed`), not because it paid for itself here.

What the loop spends its time on is the host round-trip per operation. An empty
`for (let i = 0; i < 5_000_000; i++) {}` costs 178 ns per iteration for four
`CallBuiltin`s — `GETLOCAL i`, `NUM_STEP`, `SETLOCAL i`, plus the comparison —
against node's 6 ns for the same loop. Every identifier in a node-js program is
a name lookup through the host: pop the name off the VM stack, borrow the
thread-local `JsHost`, walk the `Rc<RefCell<EnvData>>` chain, hash the string,
clone the value back. Nothing under that is a tuning problem; the fix is to stop
emitting name lookups for locals and give them fusevm frame slots
(`Op::GetSlot`/`SetSlot`, which is also what makes a block JIT-eligible).

## FIXED — locals were name lookups; the ones nothing can reach are frame slots now

Every identifier in a node-js program used to be a hash lookup through the host.
`let s = 0; for (let i = 0; …)` compiled to `CallBuiltin(GETLOCAL)` /
`CallBuiltin(SETLOCAL)` with the name as a string constant, and each one popped
the name off the VM stack, borrowed the thread-local `JsHost`, walked the
`Rc<RefCell<EnvData>>` chain and hashed the name in every scope on the way. An
empty `for (let i = 0; i < 5_000_000; i++) {}` cost 178 ns per iteration for four
of those round-trips; node runs the same loop at 6 ns.

`src/slots.rs` decides which locals can live in the frame slot vector fusevm
already keeps, addressed by index. The rules are conservative, because a name
slotted in one place and looked up by name in another is a silent wrong answer:

1. A name any OTHER chunk can reach keeps its binding. Nested functions, arrows,
   class bodies and `try` parts each compile to their own chunk and resolve what
   they name through the environment chain, so every identifier they mention is
   off the table — but only those identifiers. A counting loop still gets slots
   in a file that also passes a callback to `map`. A direct `eval` can name
   anything at run time, so it disables the chunk outright.
2. One declaration per name; a shadowed name is left alone rather than
   scope-tracked.
3. No read before the declaration, in source order. A slot reads as `undefined`
   before its first write, which is neither node's `ReferenceError` for a `let`
   in its temporal dead zone nor the `ReferenceError` node-js answers today, so
   a name whose first mention is a read stays where those answers come from.
4. Simple identifiers only — a destructuring target or `delete x` binds through
   the host.
5. At the top level of a script, `let`/`const` only: a top-level `var` is a
   property of the global object (`var g = 1; globalThis.g` is `1`).

A parameter arrives in the call environment, so the function prologue copies each
slotted one into its slot once and every later use is a bare `GetSlot`.
Generators, async functions and `--dap` runs keep names — the first two suspend
the frame the slots live in, and the debugger reads scopes by name.

The counting loop's body is now `GetSlot / GetSlot / Add / Dup / SetSlot / Pop`,
with no host round-trip at all; what is left in it is the `NUM_STEP` builtin
behind `i++` (which is `ToNumeric`, so it is BigInt-aware) and the loop's own
`PUSH_SCOPE`/`POP_SCOPE` pair, once per loop rather than per iteration.

Minimum-of-4 user+sys CPU seconds, release build (CPU time because this machine
runs many builds at once):

| workload | before | after |
| --- | --- | --- |
| 5M-iteration `s += i` | 1.90 s | 0.88 s |
| 5M-iteration counting loop with `% 7` | 2.05 s | 1.06 s |
| 500k property reads | 0.33 s | 0.17 s |
| 1M `Math.sqrt` / divide | 0.62 s | 0.42 s |
| 200k `Map` set + get | 0.56 s | 0.49 s |
| 500k plain function calls | 0.73 s | 0.63 s |

Against node on the same machine, the 5M `s += i` loop went from 33.8x slower to
14.7x, and 500k property reads from 10.3x to 5.7x. Callback-driven work
(`sort` with a comparator, `map`/`filter` chains, method dispatch) is unchanged:
its time is in `host::invoke` per element, not in name lookups.

Verified with the 120-script parity corpus (byte-identical to node v26.7.0),
4,000 differential fuzzer cases (0 divergences) and a new `es_parity` test
covering parameters, defaults, rest, `arguments`, shadowing, a closure over a
loop variable, `try`, generators, `typeof` and calling through a slotted
binding.

Not yet: `reaches native code` is still `false`. The loop region holds one
`CallBuiltin` (`NUM_STEP`) and fusevm's block tier declines any region
containing one, so the JIT still never compiles it.

## FIXED — `i++` on a proven-Number local, and what still keeps the JIT away

The counting loop's last host round-trip was `i++`. It lowered to
`CallBuiltin(NUM_STEP)`, which exists because `x++` is `ToNumeric(x)` and has to
keep a BigInt a BigInt (`1n++` is `2n`, not `2`).

A slot the compiler can prove holds a Number needs none of that: `ToNumeric` is
the identity on it, and `Number ± 1` is a Number. `crate::slots` tracks that
proof — a local declared from a numeric literal and afterwards written only by
`++`/`--` — and the update lowers to `GetSlot`, a native `Add`, `SetSlot`. Any
other write (`i = something`, `i += n`, a `for…of` binding, a parameter, a
BigInt or string initializer) drops the name out of the numeric set and keeps
the builtin, so `let b = 1n; b++` is still `2n`.

A 5M-iteration `s += i` loop is now, in full:

    GetSlot(1) LoadFloat NumLt JumpIfFalse
    GetSlot(0) GetSlot(1) Add Dup SetSlot(0) Pop
    GetSlot(1) Dup LoadFloat(1) Add SetSlot(1) Pop
    Jump

with no `CallBuiltin` in the loop at all, where it used to hold six.

**The JIT did not compile it, and the reason was the loop's SHAPE.** `node
--tiers` reported the loop `trace-eligible=true` (it had been `false` — every
`CallBuiltin` in the body disqualified it), which is the precondition for
fusevm's trace tier. But the tracer never installed a trace: `traced=false`,
`reaches native code false`. That is fixed below.

## Which loops reach native code, and what stops the rest

With the rotation and the `for (;;)` back edge below, loop SHAPE no longer
keeps anything out of fusevm's tracing JIT. What is left is the op content of
the body, and `--tiers` names the two cases distinctly — the distinction is
worth reading before optimizing anything:

- `traced=false` with `trace-eligible=true` was the SHAPE problem. No loop form
  reports that any more.
- `trace-eligible=false` is the OP problem: the body holds a `CallBuiltin`, and
  fusevm's tiers decline any region containing one. Rotation is irrelevant to
  it.

Measured on this frontend (debug build, `--tiers`):

| loop | reaches native code |
| --- | --- |
| `for (let i = 0; i < n; i++) s += i` | yes |
| `while (i < n) { s += i; i++ }` | yes |
| `do { s += i; i++ } while (i < n)` | yes |
| `for (;;) { s += i; i++; if (…) break }` | yes |
| `for (const v of a) s += v` | no — `trace-eligible=false` |
| a body calling `Math.sqrt`, `Map.get`, `arr.push`, or reading `o.x` | no — `trace-eligible=false` |

`for…of` is a structural case rather than a missing optimization: its step is
`FORITER`, a host call that runs the iterator protocol, so the loop can never
present a builtin-free body while the protocol is hosted. The others are the
ordinary JS-specific lowerings (`CallBuiltin(BINOP)` for `&`, `GETATTR` for a
property read); each would need its own proof that the JS coercion is
unnecessary before it could become a native op.

Two gates checked here and found NOT to apply, so they are not worth
re-investigating on this frontend: a statement-position `if` inside a loop does
not make it trace-ineligible (`--tiers` reports `traced=true` for a counted loop
whose body is a bare `if`), and no loop form emits a stack-imbalancing
`LoadUndef`.

## FIXED — every `require` re-walked the filesystem, cached module or not

`module::require` resolved its specifier on every call: a `node_modules` walk
for a bare name, a set of extension probes for a relative one, then
`std::fs::canonicalize`. Only AFTER all of that did it consult the module cache
— so a program that requires the same specifier in a loop, or a dependency graph
where twenty modules require the same helper, paid the full filesystem cost
every time for a module that was already loaded.

Resolution is now memoized per `(specifier, from_dir)`. Node keeps the same
table (`Module._pathCache`) with the same consequence: a file that appears after
a specifier has already resolved is not picked up by a later `require` of it.

Measured on debug builds, wall clock, the baseline built from `git archive` of
the parent commit into its own tree:

| workload | before | after | |
| --- | --- | --- | --- |
| 12,000 cached `require`s (40 modules x 300) | 599-633 ms | 380-406 ms | 1.57x |
| cold `require('express')` (200 files) | 475-590 ms | 460-534 ms | ~1.05x |

The cold load is dominated by parsing and compiling ~3.4 MB of JavaScript, which
this does not touch. Bytecode-caching those modules was tried in an earlier
round and MEASURED SLOWER — deserializing 118 bincode blobs cost more than
recompiling — and reverted; do not retry it without a new measurement.

## FIXED — every `for` and `while` was lowered in a shape the tracing JIT refuses

fusevm's tracing JIT only closes a trace on a CONDITIONAL backward branch.
`compile_while` and `compile_for` emitted the test at the TOP and closed the
loop with an unconditional `Jump` back to it, so the recorder recorded those
loops and then declined them — `--tiers` said `trace-eligible=true traced=false`
and `reaches native code false` for every one, and a hot loop stayed in the
interpreter however hot it got. The one loop form that already ended in a
conditional branch, `do { … } while ( … )`, traced fine, which is what made the
cause visible: the same arithmetic ran 288x faster written that way.

Both are now emitted ROTATED: the test once as an entry guard, once at the
bottom as a conditional backward branch. `continue` targets the bottom copy
(after the update clause, for a C-style `for`).

`for (;;)` has no test to branch on, and emitting the honest unconditional
`Jump` left it interpreted: fusevm's trace compiler only ever installs a trace
closed by `JumpIfTrue`/`JumpIfFalse` and silently declines a `Jump` close, so
`for (;;)` stayed in the interpreter while the identical `while (true)` — whose
condition already lowered to `LoadTrue; JumpIfTrue` — reached native code. It
now closes with that same constant-true conditional branch. Measured on a debug
build, user CPU, 3M iterations of `s += i`: **4.26 s to 0.01 s**, with `--tiers`
going from `traced=false` to `traced=true`.

Evaluation order and count are unchanged: a top-test loop runs the test `n + 1`
times for `n` iterations, and so does this. Rotation costs one copy of the
condition's code and saves one jump per iteration.

Measured on debug builds, user CPU, best of 7 with the two binaries interleaved
so machine load cannot favour either. Both sides were built from
`git archive` of the exact commits — the rotation commit and its parent —
extracted to separate trees with their own target directories, rather than by
reverting in place: a worktree that has been through a `git stash pop` on this
box can report clean while the files differ from HEAD, so `git status` is not a
usable baseline gate.

| workload | unrotated | rotated | |
| --- | --- | --- | --- |
| 5M `s += i` in a function | 7.89 s | 0.02 s | 394x |
| `fib(27)` | 4.17 s | 4.08 s | 1.02x |
| 1M `Math.sqrt` / divide | 4.99 s | 4.96 s | 1.01x |
| 300k array map/filter/sum | 3.31 s | 2.86 s | 1.16x |
| 200k `Map` set + get | 1.46 s | 1.50 s | 0.97x |
| 500k property reads | 1.52 s | 1.44 s | 1.06x |
| 5M `s += i & 7` | 9.79 s | 9.45 s | 1.04x |
| 200k string appends | 2.87 s | 2.84 s | 1.01x |

Only the first reaches native code; the rest sit within a few percent either
way, which is the expected result — rotation changes which loops the tracer can
compile, not how the interpreter runs the ones it cannot.

What still keeps the others interpreted is the `CallBuiltin` in their bodies.
The nearest of them is the bitwise loop: JS `a & b` is
`ToInt32(a) & ToInt32(b)`, which lowers to `CallBuiltin(BINOP)` even though
fusevm has a native `Op::BitAnd`. Using the native op would need the ToInt32
coercion proven away first, and that has not been done.

## FIXED — the process's own observables: exit status, exit events, raw stdout

Four things about how a program ENDS, and one about how it writes, none of
which any harness could report. `parity-scripts/run.sh` and `parity_fuzz` both
compared the exit status as zero-vs-nonzero, and `process.exitCode = 3` prints
nothing — so with stdout empty on both sides and the status collapsed to a
boolean, there was nothing left to compare. Both harnesses now compare the code
exactly (see the harness section in README).

- **`process.exitCode` was a decoration.** It stored and read back, and the
  process still exited 0. It is Node's accessor now, ported from
  `lib/internal/bootstrap/node.js`: a numeric string coerces (`"0x10"` exits 16,
  `"  "` exits 0), a non-numeric or empty string is `ERR_INVALID_ARG_TYPE`, a
  non-integer is `ERR_OUT_OF_RANGE`, and `null`/`undefined` clear the slot.
  `process.exit()` with no argument uses it.
- **`process.on('exit')` and `process.on('beforeExit')` never fired at all.**
  Both run now: `beforeExit` when the loop drains on its own (again if a
  listener schedules more work), `exit` exactly once — on the normal path, on
  `process.exit()`, and on an uncaught exception. A code an `exit` listener
  assigns wins; an uncaught exception forces 1 first, as Node does.
- **`process.once` was an alias of `process.on`.** The listener fired on every
  emit and stayed in `process.listeners()`.
- **`process.stdout.write` put every chunk through `ToString`.**
  `write(Buffer.from([0xff,0xfe,0x41]))` printed the 15 bytes of
  `[object Object]`; `write('4142','hex')` printed the four characters of the
  literal instead of the two bytes `AB`. Byte views go out untouched now and a
  string chunk is decoded with its encoding, with Node's `ERR_INVALID_ARG_TYPE`
  for anything else. The host's capture buffer became `Vec<u8>` so the byte path
  is real rather than a `String` round trip that would reintroduce `U+FFFD`.
- **`-p`/`--print` did not exist** — `node -p '1+1'` was
  `error: unexpected argument '-p' found`.

Two corpus assertions that were green throughout are worth recording, because
each was shaped so it could not fail: `parity-scripts/lang/26_process_exit.js`
registered `process.on("exit", () => {})` with an EMPTY body, which cannot tell
"fires" from "never fires"; and `parity-scripts/stdlib/20_process.js` asserted
`typeof process.exitCode === "undefined" || … === "number"`, a disjunction
satisfied whether or not the property does anything. Both are strengthened, and
neither original assertion was removed.

## FIXED — object-model gaps reachable from a one-line `-e`

- **`Error.prototype.toString` did not exist.** `Object.prototype.toString`
  inherited through to errors instead — and merely READING `Error.prototype` or
  `Object.prototype` materialises that thunk. `x instanceof Error` performs that
  read, so ordinary code flipped `String(err)` from `Error: m` to
  `[object Error]` for the rest of the process, retroactively, including errors
  created earlier.
- **`Error.prototype` read as a THUNK, not the object errors link to.** `typeof
  Error.prototype` was `"function"`, and
  `Object.getPrototypeOf(new Error("x")) === Error.prototype` was false. Fixing
  it also fixed `Object.getPrototypeOf(TypeError.prototype) === Error.prototype`
  and `Object.getPrototypeOf(new TypeError("x")) === TypeError.prototype`.
- **`/` never ran `ToPrimitive`.** It is a builtin rather than a native op
  (fusevm's `Op::Div` disagrees with JS on a zero divisor), so it bypassed the
  numeric hook that `+ - * % **` go through: `({valueOf(){return 7}}) / 2` was
  `NaN` where `* 2` was `14`, and `new Date(2) / 1` was `NaN` instead of `2`.
- **A computed object-literal key skipped `ToPropertyKey`.** `{ [obj]: 1 }` keyed
  on `"[object Object]"` while `a[obj] = 1` keyed on the `toString` result.
- **`Symbol.keyFor` returned the DESCRIPTION**, so every symbol looked
  registered: `Symbol.keyFor(Symbol("k"))` was `"k"` rather than `undefined`.
- **`__proto__` answered only for plain objects and only from an explicit
  link.** `[].__proto__` was `undefined` and `({}).__proto__` was `null`, while
  `Object.getPrototypeOf` was right for both. The setter re-linked
  unconditionally, so `o.__proto__ = 5` set the prototype to the number 5; it
  takes only an Object or `null` now, and on a null-prototype object (which
  inherits no such accessor) the assignment is an ordinary own-property write.
- **`RegExp.prototype.flags` returned the literal's spelling** rather than the
  spec's canonical order — `/a/gid.flags` was `"gid"`, node says `"dgi"` — and
  `hasIndices`/`unicodeSets` were absent.
- **`Boolean.prototype` had no methods.** A boolean is not a heap object here, so
  `true.toString()` threw `is not a function`.
- **`BigInt(1e21)` threw** (`Number.prototype.toString` goes exponential at
  1e21 and `parse_bytes` cannot read `"1e+21"`), and
  **`(1e21).toLocaleString()` printed `1e,+21`** — the thousands separator
  applied to the exponent. Note the two take deliberately DIFFERENT sources:
  `BigInt` uses the f64's exact decimal expansion, so `BigInt(1e30)` is
  `1000000000000000019884624838656n` as in node, while `toLocaleString` expands
  the SHORTEST repr, so `(1e100).toLocaleString()` is 1 followed by a hundred
  zeros. Both measured, neither assumed.

## FIXED — the locale surface, and why it is machine-independent

Most of `toLocale*` was missing outright: `String.prototype.toLocaleLowerCase`/
`toLocaleUpperCase`/`toLocaleString`, `Object.prototype.toLocaleString`,
`Array.prototype.toLocaleString`, and all three `Date.prototype.toLocale*` forms
threw `is not a function`, and `BigInt.prototype.toLocaleString` skipped
thousands grouping. All are implemented, in the fixed en-US shape this runtime
already used for `Number.prototype.toLocaleString`, at UTC, with the
`locales`/`options` arguments accepted and ignored.

`Number.prototype.toLocaleString` and `BigInt.prototype.toLocaleString` now
HONOR their `options` bag (`src/numfmt.rs`), still in the en-US shape: the digit
options (`minimumIntegerDigits`, `minimum`/`maximumFractionDigits`,
`minimum`/`maximumSignificantDigits`, with ECMA-402's defaults and its
`RangeError`s), `useGrouping` (including `"min2"`), `signDisplay`, and the
`percent` and `currency` styles (`currencyDisplay: "code"` too). Rounding is
ICU's, on the SHORTEST decimal form, half away from zero — `(1.005)
.toLocaleString('en-US', {maximumFractionDigits: 2})` is `1.01` where `toFixed`
gives `1.00`. The currency symbols and fraction digits are a table generated from
node v26.10.0's ICU. Before, every option was dropped, so
`(1234.5).toLocaleString('en-US', {style: 'currency', currency: 'USD'})` printed
`1,234.5` instead of `$1,234.50`. Verified byte-for-byte by
`parity-scripts/data/27_number_locale_options.js`. Still not modelled, each a
divergence rather than a refusal: the `locales` argument, `notation`
(`compact` prints the plain number), `currencyDisplay: "name"`/`"narrowSymbol"`
(print the symbol), and the unit label of `style: "unit"` (prints the number
alone).

`Date.prototype.toLocaleString`/`toLocaleDateString`/`toLocaleTimeString` now
HONOR their `options` bag too (`src/datefmt.rs`), in the en-US shape. The bag
becomes an ICU skeleton exactly as V8 builds it (ECMA-402 `ToDateTimeOptions`
defaults, the hour cycle from `hour12`/`hourCycle` — a defaulted hour keeps only
the 12/24 split of `h11`/`h24`, an explicit one keeps the cycle), and the
skeleton becomes a pattern through a port of ICU's `DateTimePatternGenerator`
(`getBestRaw`'s distance search and tie-break, `adjustFieldTypes`,
`getBestAppending` with en's `appendItems`, and the date/time glue chosen by the
month width — `", "` or `" at "`) over en's `availableFormats`, from ICU 79 /
CLDR 49 (the data node v26.12.1 ships). So the odd
combinations come out as node prints them: `{day: '2-digit', hour: '2-digit',
second: 'numeric', hour12: false}` is `09, 9 (hour: 13)`. `dateStyle`/
`timeStyle`, day periods (`in the morning`, `noon`), fractional seconds, every
`timeZoneName` form, and `timeZone` — UTC under its aliases, `±HH:MM` offsets,
`Etc/GMT±N`, and any IANA name, read from the system zoneinfo (`src/tzif.rs`,
transitions plus the footer's POSIX rule) — are covered, along with V8's
`RangeError`/`TypeError` wordings. Two option matrices (23,328 and 36,534
output lines: every component combination, then day periods × fractions ×
zone names × cycles × zones × styles) are byte-identical to node v26.10.0;
`parity-scripts/data/28_date_locale_options.js` samples them. Before, every
option was dropped: `{weekday: 'long', year: 'numeric', month: 'long', day:
'numeric'}` printed `2/29/2024`. Still not modelled: the `locales` argument,
and a zone's GENERIC name (`timeZoneName: 'shortGeneric'`/`'longGeneric'`)
outside UTC, `GMT` and the US zones. Specific names (`short`/`long`) come from
the zone's metazone (`src/tznames.rs`, round 25).

`String.prototype.normalize` remains the identity (no normalization tables) but
now VALIDATES the form: node throws `RangeError` outside NFC/NFD/NFKC/NFKD, and
a try/catch support probe used to be told every form worked.

**node-js reads no `LANG` or `LC_ALL` anywhere**, and that is a property worth
stating rather than a coincidence: the number formats are hardwired to en-US,
`normalize` to the identity, and `toUpperCase`/`toLowerCase` to Rust's
locale-INDEPENDENT Default Case Conversion, which is what the spec mandates for
the non-`Locale` forms. `TZ` is the one input read: `Date`'s local time follows
it through the C library's `localtime_r`, as node's does. Reference `node`
follows the rest too — `(1234.5).toLocaleString()` is `1.234,5` under `de_DE`,
and `'ä'.localeCompare('z')` is `1` under `sv_SE` and `-1` under `de_DE` — and
`new Date(0).getHours()` is `9` under `Asia/Tokyo` in both. All three harnesses
therefore PIN `TZ=UTC LANG=LC_ALL=en_US.UTF-8` rather than inheriting the
developer's, so a corpus case touching the locale surface cannot pass on one
machine and fail on another; the zone-dependent `Date` cases name their zone in
`tests/es_parity.rs` instead.

`localeCompare` is unchanged and still the ASCII approximation documented above:
it diverges from ICU for any non-ASCII input (`'ä'.localeCompare('z')` is `1`
here, `-1` in node), ignores the `locales` and `options` arguments, and does not
raise node's `RangeError: Invalid language tag` for a malformed tag.

## FIXED in round 6 — the reference wordings that were frozen in the source

Round 6 audited every string literal in `src/` that purports to be node's own
words. Each row was measured against node v26.7.0 before and after.

**The round's theme, found here exactly once.** `new URL("/x")` threw
`TypeError: Invalid URL: /x` from `src/stdlib/url.rs` while the sibling
`url_legacy::invalid_url` was already emitting the current
`TypeError [ERR_INVALID_URL]: Invalid URL`. One code path had been updated and
the other had not, and no version gate can see a string frozen in the source.

**Fabricated — text no node ever printed:**

| site | was | node v26.7.0 |
| --- | --- | --- |
| `process.chdir("/nope")` | `ENOENT: No such file or directory (os error 2), chdir '/nope'` (Rust's `io::Error` Display) | `ENOENT: no such file or directory, chdir '<cwd>' -> '/nope'` |
| `crypto.createHash("nope")` | `Digest method not supported: nope` | `Digest method not supported` |
| `[...5]` | `number is not iterable` (the `typeof`) | `5 is not iterable` (the VALUE) |
| `FinalizationRegistry#register(1,2)` | `…register: target must be an object` | `…register: invalid target` |
| `FinalizationRegistry#unregister(1)` | `…unregister: unregister token must be an object` | `Invalid unregisterToken ('1')` |
| `util.styleText("nope","x")` | `must be a valid util.inspect.colors key` | enumerates every accepted name |
| `stream.pipeline()` | `pipeline requires at least one stream` | `The "streams[stream.length - 1]" property must be of type function. Received undefined` |

`styleText`'s list is now GENERATED from the same `(name, open, close)` table the
lookup reads, so a style cannot be accepted-but-unlisted, and the count is never
written down.

**Stale — a real wording that had drifted from its sibling.**
`BigInt.prototype.toString(37)` said `radix must be between 2 and 36` where V8
says `radix argument must be`. Both `toString` sites now share one constant —
and `Number.prototype.toString` gained the validation it never had at all: an
out-of-range radix silently fell back to base 10, so `(1).toString(37)` returned
`"1"` and a support probe was told every radix worked.

**Missing `code` — the message matched, `err.code` was `undefined`** at
`new URL`, `fileURLToPath`, `require()` (`MODULE_NOT_FOUND`),
`validateHeaderName`/`validateHeaderValue` (both forms), `buf.swap16`,
`timingSafeEqual`, `randomInt`, `process.exit` (both forms) and `process.kill`.

Node does NOT bracket the code uniformly, and the difference is observable:

| | `String(err)` | `err.code` |
| --- | --- | --- |
| JS layer (`process.exit(1.5)`) | `RangeError [ERR_OUT_OF_RANGE]: …` | set |
| native layer (`new URL("/x")`) | `TypeError: Invalid URL` | set |

So there are two constructors (`host::coded_error` and
`host::plain_coded_error`); one head form would have to pick one and be wrong
about the other.

**Deliberate divergences, deliberately left alone:** the terse `node: <reason>`
where node prints a V8 stack, `localeCompare`'s ASCII approximation,
`normalize` as the identity, and a lone surrogate rendering as `U+FFFD`.

## FIXED in round 6 — Rust names that look like the reference's

| lookalike | symptom |
| --- | --- |
| `(x + 0.5).floor()` as `Math.round` | `Math.round(0.49999999999999994)` was 1 (must be 0); `Math.round(4503599627370497)` perturbed an exact integer |
| `f64::powf` as `Math.pow`/`**` | IEEE `pow` makes `(-1) ** Infinity` and `1 ** NaN` equal 1; the spec says NaN |
| `f64 as i64 as u32` as `ToInt32` | Rust SATURATES an out-of-range float cast, so `1e300 | 0` was -1 and `1e300 >>> 0` was 4294967295 — both are 0 in every engine |
| `>` / `<` for `Math.max`/`min` | cannot separate +0 from -0, so `Math.max(-0, 0)` kept the -0 |
| `char::is_whitespace` as ECMA `WhiteSpace` | differs in BOTH directions: `U+FEFF` is JS whitespace and not Unicode `White_Space`; `U+0085` is the reverse |
| `i64::from_str_radix` in `parseInt` | overflowed past ~19 digits into `NaN` |
| longest plausible run in `parseFloat` | is not the longest VALID prefix: `parseFloat("1e")` was `NaN`, not 1 |

Nine `Math` members did not exist at all — `imul`, `log1p`, `expm1` and the six
hyperbolics; `typeof Math.imul` was `undefined`. Their results are within 1 ULP
of node over a 2178-point sweep. That residue is macOS libm against V8's fdlibm
and is not specific to the new members: it also affects `tan` (39 points),
`atan` (19) and `cbrt` (12), which this round did not touch.

`**` moved off fusevm's native `Op::Pow` onto a builtin, so `cache::SCHEMA` went
7 → 8; a v7 blob still carries `Op::Pow` and would replay the IEEE answer from
cache. The `Math.*` additions needed no bump, and that is measured rather than
assumed: `--dump-bytecode` is byte-identical for a known and an unknown `Math`
method name, because the name is a constant and dispatch happens at run time.

## FIXED in round 6 — identity, and the assertions that could not see it

`process.env`, `process.argv`, `process.execArgv`, `process.versions` and the
three std streams were rebuilt on every read. `process.env === process.env` was
`false`, and `process.env.NODE_ENV = "production"` wrote to a throwaway object
and read back `undefined`. They are memoized for the host's lifetime now.

`globalThis` was an empty bag: `globalThis.process`, `.console`, `.Math` and
`.JSON` were all `undefined`, so `process === globalThis.process` was `false`
and any `globalThis.X` feature probe reported the feature missing. A read off
the global object now falls through to the same lazy binding the bare
identifier gets, and `globalThis.x = 1` creates a real global binding (it used
to set an own property that the bare `x` could not see). The CommonJS wrapper
locals (`require`, `module`, `exports`, `__filename`, `__dirname`) stay OFF the
global object, as in node.

None of that was visible to the corpus, because `parity-scripts/stdlib/20_process.js`
checked the whole surface with `typeof x === "string"` — satisfied by any
string. Those lines are kept and each is now paired with a check that re-derives
the same read from an independent source (`process.argv[0] === process.execPath`,
`process.version.slice(1) === process.versions.node`) or compares identity.

The same sweep found `typeof process.hrtime.bigint === "function"` answering
`true` while CALLING it threw `bigint is not a function` — an existence check
that a missing implementation satisfies. `hrtime.bigint` is implemented, and the
corpus now calls it.

A `buf.readXxx(offset)` past the end returned 0 rather than throwing, which is
indistinguishable from a buffer that really holds a zero there. All six
fixed-width reads validate now (`ERR_OUT_OF_RANGE`, or
`ERR_BUFFER_OUT_OF_BOUNDS` when the buffer could never hold the value), and
`parity-scripts/stdlib/17_buffer_statics.js` exercises each failure mode instead
of only the truthiness conjunction `safe-buffer` evaluates.

`tests/embed.rs::output_before_a_throw_is_kept` asserted `result.is_err()`,
which a parse failure or an unbound name satisfies just as well as the `throw`
under test. It pins the error text now.

## FIXED in round 6 — `assert`'s error class and generated messages

`e.name` was `Error` and `e.message` was
`AssertionError [ERR_ASSERTION]: 1 strictEqual 2`. Two separate faults:

1. `"AssertionError"` was not in `host::ERROR_NAMES`, so `synth_error` failed
   the class check on the `AssertionError [ERR_ASSERTION]: …` head and fell into
   the `Error` branch keeping the WHOLE head as the message — a prefix node
   keeps out of `.message` entirely (it appears only in `.stack`). It is a
   recognized name now, and still NOT a global: node exposes the class only as
   `assert.AssertionError`, and `GLOBAL_FUNCS` is a separate table.
2. Every comparison generated `{actual} {op} {expected}`, so `strictEqual(1, 2)`
   produced `1 strictEqual 2` — the operator NAME substituted where node writes
   a heading. That shape is correct only for the two loose forms.

Each comparison now carries node's own shape, measured on v26.7.0:

| call | node v26.7.0 `.message` |
| --- | --- |
| `equal(1,2)` | `1 == 2` |
| `strictEqual(1,2)` | `Expected values to be strictly equal:\n\n1 !== 2\n` |
| `notStrictEqual(1,1)` | `Expected "actual" to be strictly unequal to: 1` |
| `deepEqual(x,y)` | `Expected values to be loosely deep-equal:` + both sides |
| `notDeepStrictEqual(x,x)` | `Expected "actual" not to be strictly deep-equal to:` + the value |

Two residues, both narrower than the wording gap they replaced:

- **`ok(false)`** — node appends an echo of the failing SOURCE LINE
  (`\n\n  a.ok(false)\n`), which needs the call site's text. The heading matches.
- **A non-primitive operand renders single-line.** Node's assert calls
  `util.inspect` with `compact: false`, so `{a: 1}` becomes `{\n  a: 1\n}`;
  here it stays `{ a: 1 }`. The message STRUCTURE matches; only the inspect
  mode differs. `deepStrictEqual` between two objects additionally renders a
  `+ actual - expected` structural diff, which needs a line-oriented differ over
  inspect output and is not reproduced; its primitive form is exact.

## FIXED in round 6 — lone surrogates in a string literal

A `\uD800` escape was DROPPED by the lexer rather than substituted, so
`"\ud800".length` was 0 where this runtime's own documented `U+FFFD` policy
requires 1 — the policy exists precisely to keep the code-unit arithmetic exact,
and dropping the unit broke the invariant instead of implementing it.

An in-literal surrogate PAIR is also rejoined now: `"\ud83d\ude00"` is the
ordinary ASCII-safe way to write an astral character, and decoding each half
independently turned every such literal into two `U+FFFD`s. Two SEPARATE
literals still cannot rejoin (`"\ud83d" + "\ude00"`), which is the documented
Rust-`String` boundary above, not a new gap.

## FIXED in round 7 — the divergences user code cannot catch

Every entry below was a `fatal runtime error: stack overflow` abort (exit 134),
a hang, or a silent success where node throws. A panic is a parity divergence
even when the happy path matches, because `try`/`catch` cannot see it.

### The native stack is bounded, and running out of it is a `RangeError`

A JS call is a Rust recursion — `host::run_user_func_nt` pushes a `Frame`, then
`run_chunk_on` builds a whole `fusevm::VM` on the stack and runs the body, whose
own calls land back there. Nothing bounded that, so unbounded JS recursion
walked off the end of the OS stack and killed the process. Two changes:

- **`main` runs the program on a 256 MiB thread** (`lib.rs::run_on_js_stack`),
  and each generator/async coroutine gets 16 MiB instead of corosensei's 1 MiB
  default. Both are `PROT_NONE` reservations faulted in on use, and a refused
  reservation falls back rather than failing. On the OS default 8 MiB stack a
  debug build managed **83** frames — measured, `node -e 'function
  f(n){if(n<=0)return 0;return 1+f(n-1)} f(84)'` aborted.
- **`host::stack_exhausted` throws before the stack runs out**, comparing the
  live stack pointer against a floor derived from the RUNNING stack's real
  bounds (pthread on the entry thread, `Stack::limit()` on a coroutine). A frame
  count would have been wrong: a node-js frame is ~98 KiB in a debug build and
  far less in release.

| case | node v26.7.0 | node-js before | node-js now |
| --- | --- | --- | --- |
| `function f(){return f()}; f()` | `RangeError: Maximum call stack size exceeded` | abort, exit 134 | same `RangeError`, catchable, `instanceof RangeError` |
| `({valueOf(){return this+1}}) + 1` | same `RangeError` | abort | same `RangeError` |
| `p={toString(){return String(p)}}; String(p)` | same `RangeError` | abort | same `RangeError` |
| deep recursion inside a `function*` body | same `RangeError` | abort at ~10 frames (1 MiB coroutine stack) | same `RangeError` |
| `a=[1]; a.push(a); a.flat(Infinity)` | same `RangeError` | abort | same `RangeError` |
| `f(1000)` (ordinary recursion) | `1000` | abort above 83 | `1000` |

A finished generator now releases its coroutine — and its stack mapping — as
soon as the body returns. `host.generators` only ever grows, so without that a
20 000-iteration `await` loop held 20 000 stack reservations for the life of the
process.

### `Array.prototype.join` cuts its own cycle

`join`, `toString` and `toLocaleString` are the one graph walk the language
leaves unbounded, and every engine keeps a JoinStack: a receiver already being
joined contributes the EMPTY STRING instead of recursing. node-js had no such
cut and aborted. Only RE-ENTRANCE is cut, not repetition.

| case | node v26.7.0 | node-js before |
| --- | --- | --- |
| `a=[1]; a.push(a); a.push(2); a.join('-')` | `"1--2"` | abort |
| `d=[]; d.push(d); String(d)` / `d.toString()` / `` `${d}` `` | `""` | abort |
| `e=[1]; e.push(e); [e,e].join('|')` | `"1,|1,"` | abort |
| `g=[1]; g.push(g); g.toLocaleString()` | `"1,"` | abort |

### A Map/Set inspects at its nesting depth

Both rendered their members through `inspect`, which restarts at indent 0, so
the depth gate never fired. Two consequences, one cosmetic and one fatal: nested
Maps printed a level too deep at every depth, and a self-referential Map or Set
recursed until the process aborted.

| case | node v26.7.0 | node-js before |
| --- | --- | --- |
| four nested `Map`s | `Map(1) { 'a' => Map(1) { 'b' => Map(1) { 'c' => [Map] } } }` | one level deeper, no `[Map]` |
| `new Map([['k',[1,[2,[3,[4]]]]]])` | `Map(1) { 'k' => [ 1, [ 2, [Array] ] ] }` | `[ 1, [ 2, [ 3, [Array] ] ] ]` |
| `m=new Map(); m.set('m',m); console.log(m)` | `<ref *1> Map(1) { 'm' => [Circular *1] }` | abort |

### Length arithmetic is checked before the allocation

| case | node v26.7.0 | node-js before |
| --- | --- | --- |
| `'a'.repeat(2**40)` | `RangeError: Invalid string length` | hang — building a 1 TiB `String`, killed at 10s |
| `'abc'.padStart(2**40,'x')`, `'ab'.padEnd(536870889,'x')` | same | hang |
| `new Array(2**32)`, `a.length = 2**32` | `RangeError: Invalid array length` | hang — four billion elements |
| `new Array(-1)`, `new Array(1.5)` | same | `[ -1 ]` / `[ 1.5 ]` — the argument became an ELEMENT |
| `a.length = -1`, `a.length = 'x'` | same | silently ignored |

`host::MAX_STRING_LENGTH` is `536870888` — V8's `String::kMaxLength` on a 64-bit
build, and the value `require('buffer').constants.MAX_STRING_LENGTH` reports on
node v26.7.0. What is bounded is the RESULT, so `''.repeat(2**53)` is still `''`
and `'ab'.padStart(2**40,'')` is still `'ab'` (the empty-filler short-circuit
comes first, as it does in V8). The array test is `ToUint32(len) === ToNumber(len)`
(10.4.2.4), so `a.length = '3'` is `3` and `new Array(-0).length` is `0`.

### Error SHAPE: the constructor, not the message

Each of these was a silent SUCCESS in node-js — a right-looking program with no
error at all, which no message audit can see.

| case | node v26.7.0 | node-js before |
| --- | --- | --- |
| `Object.create(1)` / `('s')` / `(undefined)` | `TypeError: Object prototype may only be an Object or null: …` | built a normal object |
| `Object.defineProperty(1, 'a', {})` | `TypeError: Object.defineProperty called on non-object` | returned, wrote nothing |
| `Object.defineProperty({}, 'a', 1)` | `TypeError: Property description must be an object: 1` | returned, wrote nothing |
| `Object.setPrototypeOf(null, {})` | `TypeError: Object.setPrototypeOf called on null or undefined` | returned `null` |
| `Object.setPrototypeOf({}, 1)` | `TypeError: Object prototype may only be an Object or null: 1` | linked the primitive |
| `Object.setPrototypeOf(Object.freeze({}), {})` | `TypeError: #<Object> is not extensible` | re-linked the frozen object |
| `Object.keys/values/entries/getOwnPropertyNames/getOwnPropertySymbols/getOwnPropertyDescriptor/assign` on `null` | `TypeError: Cannot convert undefined or null to object` | empty result |
| `Symbol() + ''`, `` `${sym}` ``, `[sym].join()` | `TypeError: Cannot convert a Symbol value to a string` | rendered `Symbol(desc)` |
| `Symbol() + 1`, `Symbol() * 1`, `-Symbol()`, `Number(Symbol())` | `TypeError: Cannot convert a Symbol value to a number` | `NaN` / concatenation |
| `new (function*(){})()`, `new (async function(){})()`, `new (()=>{})()`, `new ({m(){}}).m()` | `TypeError: … is not a constructor` | ran the body, returned a half-built instance |

The checks do not over-reject, and that half is pinned too: a primitive is
object-coercible (`Object.keys(1)` is `[]`), a nullish SOURCE to `assign` is
skipped, re-setting the SAME prototype stays legal on a frozen object
(`Object.setPrototypeOf(Object.freeze({}), Object.prototype)`), and
`String(sym)`, `sym.toString()`, `sym.description` and a symbol PROPERTY KEY all
still work — those are the documented exceptions (22.1.1.1 step 2a).

### `AssertionError` carries node's whole property set

A failing assertion raised an internal `Name [CODE]: message` string, and the
error a `catch` received was synthesized from that string alone: `code`,
`message` and `stack` and nothing else. Everything a test runner reports —
`err.actual`, `err.expected`, `err.operator`, `err.generatedMessage` — was
`undefined`, and `err.constructor.name` said `Error` while `err.name` said
`AssertionError`. The failure now parks a real object in `host.exc`, so the
thrown VALUE is the object and the string stays only for the uncaught print.

Measured on node v26.7.0, `Object.keys(err)` is
`["generatedMessage","code","actual","expected","operator","diff"]` — in that
order — while `name`, `message` and `stack` are own but non-enumerable. The
`operator` is the METHOD name for the strict/deep forms (`strictEqual`,
`notStrictEqual`, `deepStrictEqual`, …) and the OPERATOR for the two loose ones
(`==`, `!=`); `ok(x)` reports `actual: x` against `expected: true` under `==`;
`fail`/`throws`/`doesNotThrow` report `operator` as their own method name with
`generatedMessage: false`. `diff` is `"simple"` for every failure form measured.

### Test-suite census (round 7 theme B)

101 test functions across the seven files in `tests/` were checked for a body
that can execute ZERO assertions. Two could, and both were in `tests/ffi.rs`:
`rust_block_exports_are_callable_across_all_v1_signatures` and
`rust_block_with_no_exports_errors` each `return`ed early when `rustc` was not
runnable, reporting PASS having asserted nothing. The guard is now a hard
`assert!`: `cargo test` built the binary under test with the very toolchain
being probed, so an absent compiler is a broken environment rather than a reason
to pass.

`tests/parity.rs` had a subtler form — the corpus is walked off disk, and an
empty `examples/` satisfies `files.len() == expected.len()` as `0 == 0` and then
loops zero times. It now asserts a floor on the corpus size. The parser helpers
in `name_registry.rs` and `opcode_ids.rs` already carried that floor
(`out.len() > 40`, `> 60`, `> 30`, `> 50`, `!out.is_empty()`), so those tests
could not go vacuous; `embed.rs`, `timers.rs` and `es_parity.rs` have no
conditional assertion paths at all.

## FIXED in round 8 — verified against node v26.10.0

Each is pinned by a test in `tests/es_parity.rs`.

| was | now |
| --- | --- |
| `this` before `super()`, a second `super()`, or no `super()` in a derived constructor ran silently | node's `ReferenceError`s, and `TypeError` for a primitive return |
| the class body's binding of the class name was assignable | `TypeError: Assignment to constant variable.` |
| `Number.prototype.valueOf()` aborted on a stack overflow; `Number/String/Boolean/BigInt.prototype` methods took any receiver | `<Ctor>.prototype.<m> requires that 'this' be a <Ctor>` |
| `pf.call()`, `apply`, `bind`, `toString` on a callable Proxy aborted on a stack overflow | run against the proxy's `apply` trap |
| `Buffer.alloc(-1)` / `('x')` returned an empty buffer; `Buffer.alloc(2**53)` aborted | `ERR_OUT_OF_RANGE` / `ERR_INVALID_ARG_TYPE` |
| `path.*` coerced any argument | `ERR_INVALID_ARG_TYPE` naming node's parameter; a function is reported as `function <name>` |
| `url.resolve` was RFC 3986 resolution | a port of `Url.prototype.resolveObject` (988-pair cross product identical) |
| RegExp `\0`, octal, `\cX`, a reference to an unset group, `(?i)` | see "Regular expressions" below |
| `new URL(bad)` had no `input` / `base` own properties; an object argument was stringified without its own `toString`; an uncaught one printed its internal marker bytes to stderr | `{"code":"ERR_INVALID_URL","input":…,"base":…}` as in node; both arguments go through ToString; stderr reads `TypeError: Invalid URL` |
| `new URL` took the host verbatim: no IPv4 number forms, IPv6 compression, IDNA or forbidden-code-point check, any text as a port, `http:///a` kept an empty host, and `foo://h/` reported a tuple origin | the WHATWG host parser (`url::Host`), port range and leading-zero rules, special-scheme slash skipping, and `null` origin for non-special schemes — a 60-input sweep matches node |
| `Buffer.prototype` lost its `Uint8Array.prototype` parent when a Buffer was built before anything touched `Uint8Array` | the typed-array chain is built whichever is reached first |
| `new URL` split on `://`: opaque-path URLs (`mailto:`, `data:`, `x:`) were `Invalid URL`, `//h/p` was appended to the base's path, a fragment-only reference dropped the base query; the component setters wrote raw text (`u.pathname = 'q r'` gave `http://hq r`), and an assignment swallowed any setter's throw | the URL Standard's basic parser and setters (`url` crate), `href` setter throws `ERR_INVALID_URL`, setter exceptions propagate (`parity-scripts/stdlib/43_url_whatwg.js`) |

Several rows of the two tables below were already closed by earlier rounds
(`DataView`, `arguments.callee`, frozen template objects, strict-mode `const`
and frozen writes, array holes, the `arguments` brand, `normalize`) and were
removed after being re-run against node v26.10.0.

## FIXED in round 9 — verified against node v26.10.0

Each is pinned by a test in `tests/es_parity.rs`.

| was | now |
| --- | --- |
| `Function.prototype.toString` gave `function f() { [code] }` for every script function, and `String(C)` gave `class C { }` | the exact source text, including methods, accessors, arrows, classes and functions inside `${}` fields; `structuredClone(fn)` and `Set.prototype.union.call(fn)` quote it as node does |
| a non-ASCII identifier (`const é`), a BOM, NBSP or other Zs space, and LS/PS were `SyntaxError: unexpected character` | IdentifierStart is any Unicode letter; WhiteSpace and LineTerminator follow 12.2/12.3 |
| a `#!` hashbang line was a `SyntaxError`, in the entry script and in a required module | a comment at the start of the source |
| `util.inspect` printed `[Function: af]` for async, generator and async-generator functions | `[AsyncFunction: af]`, `[GeneratorFunction: g]`, `[AsyncGeneratorFunction: ag]` |
| an Array subclass instance inspected as a bare array | `Bar(2) [ 1, 2 ]` |
| `Object(1n)` inspected as `[String: 1n]`; `arguments` as a plain array | `[BigInt: 1n]`, `[Symbol: Symbol(s)]`; `[Arguments] { '0': 1 }` |
| `Number.parseInt !== parseInt`, and every bare reference to a builtin was a new `Set`/`Map` key | one identity per intrinsic |
| `Array.prototype.concat.call("ab", x)` split the string; array-likes and `arguments` were spread | the receiver is `ToObject(this)` and only a spreadable value is spread |
| `JSON.stringify` of a cycle threw the bare first line | V8's `--> starting at object with constructor …` / `--- property 'k' closes the circle` path |
| `new Uint8Array(-1)` was empty, `new Uint8Array('2')` iterated the string, a misaligned buffer view succeeded; `DataView`/`ArrayBuffer` bounds used generic messages | ToIndex with V8's messages (`Invalid typed array length: -1`, `start offset of Uint32Array should be a multiple of 4`, `Start offset 6 is outside the bounds of the buffer`, `Invalid array buffer max length`) |
| `ta.set(src, off)` wrote a partial prefix past the end and ignored array-likes; `TypedArray.from({length})` was empty | `RangeError: offset is out of bounds` before any write; array-likes are read by `length` |

## FIXED in round 10 — `Date` in a real zone, and live array iteration, verified against node v26.10.0

Each is pinned by a test in `tests/es_parity.rs`. The `Date` ones run under a
named `TZ`, since under the harness's `TZ=UTC` local time is UTC and none of
them shows.

| was | now |
| --- | --- |
| `new Date(y, m, …)` took its fields as UTC: under `America/New_York` `new Date(2024, 0, 31).getDate()` was 30 and `new Date(99, 0).getFullYear()` 1998 | local time, `UTC(MakeDate(…))` |
| an ISO date-time without a zone (`"2024-01-01T10:20"`) was UTC | local; a date-only form stays UTC |
| `"…30.123+01:00"` dropped the offset (the fraction read swallowed it), `"…00+05:30"` and `"…+0530"` were Invalid Dates, `"T25:00"` rolled into the next day | the Date Time String Format as V8 reads it: `Z` or `±HH:mm`/`±HHmm`, `±YYYYYY` years, `24:00` only as the end of a day |
| only the IMF-fixdate header form parsed outside ISO, so `"March 7, 2024 10:00"`, `"1/5/2024"`, `"Oct 21, 2015 7:28 PM"` and a Date's own `toString()` were Invalid Dates | V8's legacy free-form parser: month names by three letters, year-first when the first number cannot be a day, two-digit years pivoting at 50, AM/PM, zone words and signs |
| `new Date(2024, 0, 1, 1.5)` was 01:30 and `Date.UTC(…, 0.9)` kept the fraction | each field is truncated (MakeTime/MakeDay); a non-finite one is NaN |
| `getTimezoneOffset()` under UTC was `-0` | `0` |
| `for (const n of q) q.push(…)` visited one element; `for-of`, spread and `values()`/`keys()`/`entries()` iterated a snapshot taken when the loop began | an array iterator reads the array at every step (23.1.5.1): pushes are visited, a pop ends the loop sooner, a hole or index accessor reads as `a[i]`, and a finished iterator stays finished |

## FIXED in round 11 — verified against node v26.10.0

| was | now |
| --- | --- |
| a template literal's `${…}` field parsed as if at the top level: `` `${await x}` `` in an async function was `ReferenceError: await is not defined`, `` `${yield}` `` the same for `yield`, and `` `${this.#c}` `` in a class body `SyntaxError: Private field '#c' must be declared in an enclosing class` | the field parses in its enclosing context — async/generator flags, and private names checked against the enclosing class (`parity-scripts/lang/33_template_field_context.js`) |
| `readline`'s `'line'`/`'close'` listeners were stored and never called, `for await (const line of rl)` threw, and `rl.close()` did nothing — so the usual way of reading input line by line printed nothing | an Interface over `process.stdin` reads it in chunks and emits each chunk's lines synchronously (split on `\r\n`, `\n` or a lone `\r`), the unterminated tail at end of input, then `'close'`; over any other stream it follows the stream's `'data'`/`'end'`; `once`, `prependListener`, `off`, `removeAllListeners`, async iteration (a `break` closes the Interface on the next tick) and `close()` behave as in node (`tests/es_parity.rs`, `parity-scripts/stdlib/36_readline_streams.js`) |
| `fs.readFileSync(0)` opened a file named `0` (`ENOENT`), and `fs.readSync(0, buf)` was `EBADF` — the two ways a script slurps or chunks its standard input | a number is a descriptor: `0` reads standard input, an `openSync` descriptor reads to its end, an unknown one is `EBADF: bad file descriptor, fstat` |
| `fs.createReadStream(p).on(…)` and `fs.createWriteStream(p).on(…)` threw `on is not a function`: neither stream reached the EventEmitter methods. A read stream emitted no `open`/`ready`, and `end`/`close` in the same tick as `data`; a write stream ran `finish` inside `end()` and its callbacks synchronously with no argument | the emitter methods delegate to `events`; `open` carries a real descriptor, `end` and `close` follow on later ticks, and a write stream's `write`/`end` callbacks get `null` after the call returns, the `end` ones before `finish` |
| `process.stdin` accepted `'data'`/`'end'`/`'readable'` listeners and never called them, had no `read`, `pipe`, `resume` or `pause`, and `for await (const chunk of process.stdin)` threw `process.stdin is not async iterable` | standard input is a readable stream: a pump reads it in chunks, which flow as `'data'` (Buffers, or strings after `setEncoding`, a split UTF-8 sequence held for the next chunk), buffer for `read()` under `'readable'`, or feed an async iterator; then `'end'` and `'close'`; `pipe` ends its destination unless that is stdout/stderr. `readline` over standard input reads through it (`tests/es_parity.rs`) |
| `child_process.spawn` returned a finished, inert object: `child.stdout` was a Buffer (so `child.stdout.on('data')` threw), `exitCode` was already set, and `'spawn'`, `'exit'`, `'close'` and `'error'` never fired; a binary that could not start threw instead | the child still runs to completion inside `spawn`, but what happened is delivered on a later turn as node delivers it: `'spawn'`, `'data'`/`'end'` on `child.stdout`/`child.stderr` streams (`setEncoding`, `pipe`), output written straight through under `stdio: 'inherit'` (the properties `null`), `'exit'` with `exitCode`/`signalCode` (a signal by name), `'close'`; a missing binary is `'error'` then `'close'` with -2 (`parity-scripts/stdlib/37_spawn_events.js`) |
| `assert.throws(fn, error)` ignored `error`, so `assert.throws(fn, RangeError)` passed whatever `fn` threw; `doesNotThrow`, `rejects` and `doesNotReject` likewise; `assert.match` printed a one-line message and treated a non-string input as a string | a port of node's `expectsError`/`expectedException`/`expectsNoError`: an Error class (with node's "identical name but a different prototype" wording), a RegExp against `String(err)`, a validation object compared key by key and reported through the `Comparison` diff, a validation function that must return `true`, the `ERR_AMBIGUOUS_ARGUMENT`/`ERR_INVALID_ARG_TYPE`/`ERR_INVALID_ARG_VALUE` misuse errors, `Missing expected exception (Name): msg`, and `Got unwanted exception … Actual message:`; `rejects` takes a promise, a thenable or a promise-returning function (`parity-scripts/stdlib/38_assert_throws_validation.js`) |
| `Object.getPrototypeOf(RangeError)` was `null` and `Object.getPrototypeOf(Error)`/`(Math.max)` `null`; `A.isPrototypeOf(B)` was false for `class B extends A`, as was `Error.isPrototypeOf(RangeError)` | a NativeError constructor's `[[Prototype]]` is `Error`, a builtin function's `Function.prototype`, and `isPrototypeOf` walks `[[GetPrototypeOf]]` — the chain `Object.getPrototypeOf` reports (`parity-scripts/objects/12_function_prototype_chain.js`) |
| `console.log([].values())` printed `undefined` and a Map/Set iterator `CollectionIterator {}`; `Object.prototype.toString` branded both `[object Object]` and their `Symbol.toStringTag` read `undefined` | `Object [Array Iterator] {}`; `[Map Entries] { [ 1, 'a' ] }`, `[Map Iterator] { 1 }`, `[Set Iterator] { 1 }` with the entries still to come (`{  }` once drained, `... n more items` past 100, `[Object [Map Iterator]]` past the depth); `[object Array Iterator]`, `Map Iterator`, `Set Iterator` (`parity-scripts/objects/13_iterator_brands.js`) |

One limit of the standard-input pump: its read blocks the event loop while the
input has no data, so on an interactive terminal a timer that falls due meanwhile fires
only once the next line arrives. Piped and redirected input is unaffected.

## FIXED in round 12 — verified against node v26.10.0

| was | now |
| --- | --- |
| an alias was a different function object from the method it aliases: `Array.prototype[Symbol.iterator] === Array.prototype.values`, `Set.prototype.keys === Set.prototype.values`, `Map.prototype[Symbol.iterator] === Map.prototype.entries`, `Date.prototype.toGMTString === Date.prototype.toUTCString` were all `false`, so a `Map` keyed by functions saw two entries; `String.prototype.trimLeft`/`trimRight` did not exist at all, and `%TypedArray%.prototype[Symbol.iterator]` read `undefined` although `getOwnPropertySymbols` listed it | each alias is the same function as its target (`===`, `Object.is`, Map/Set keys), the Annex B trims exist with `name` `trimStart`/`trimEnd`, and `%TypedArray%.prototype` owns `[Symbol.iterator]` (`parity-scripts/objects/17_intrinsic_aliases.js`) |
| `Object.getOwnPropertyDescriptors` returned the string keys only, so a `[Symbol.toStringTag]` or `[Symbol.iterator]` member was dropped by the `Object.create(proto, getOwnPropertyDescriptors(src))` clone idiom | every key `[[OwnPropertyKeys]]` yields, strings then symbols, through a Proxy's traps as well (`parity-scripts/objects/18_own_descriptors_symbols.js`) |
| a class method or accessor under a COMPUTED key was named `''`: `class C { [Symbol.iterator]() {} }` gave `''` where node gives `[Symbol.iterator]`, likewise `get [Symbol.split]` and `[k]()` (the object-literal form was already right) | SetFunctionName runs at class-definition time for a computed key: `[description]` for a symbol, `''` for a description-less one, the `get `/`set ` prefix for an accessor (`parity-scripts/lang/24_computed_method_names.js`) |
| a symbol-keyed ACCESSOR leaked into the string-key listings under its internal spelling — `Object.getOwnPropertyNames({ get [Symbol.split]() {} })` was `[ '@@split' ]`, and `console.log` printed `'@@iterator': [Getter]` — and was missing from `Reflect.ownKeys`/`getOwnPropertySymbols` of a class prototype; the own keys of a function, a class or a class prototype kept creation order, so `static 2() {}` listed after `b` | a symbol accessor is a symbol key everywhere (printed `Symbol(…): [Getter]` after the string keys), and every listing puts the array-index keys first in ascending order (`parity-scripts/objects/19_own_key_order.js`) |
| `util.inspect` of an array truncated at `maxArrayLength` laid out one column too few: `"x".repeat(200).split("")` printed 11 per row where node prints 12 | `groupArrayElements` averages over `output.length`, which counts the `... N more items` entry, as node does |
| `String.prototype.anchor`, `big`, `blink`, `bold`, `fixed`, `fontcolor`, `fontsize`, `italics`, `link`, `small`, `strike`, `sub` and `sup` did not exist; and every `String.prototype` method called on a non-string receiver — `String.prototype.trim.call(12)` — threw `trim is not a function` | the Annex B `CreateHTML` methods (`"` escaped as `&quot;`, the value `ToString`ed even when absent), and each method runs `ToString` on a coercible receiver, a Symbol one throwing (`parity-scripts/data/30_string_html_methods.js`) |
| `Math.f16round` was absent (and `JSON` listed `stringify` before `parse`) | rounds to the nearest binary16 straight from the double, ties to even, overflowing to a signed infinity; both namespaces list their members in V8 order (`parity-scripts/data/31_math_f16round.js`) |
| `JSON.stringify(o, ["a", "a"])` emitted `a` twice, a `true`/`null`/object element of a replacer array was stringified into a key, a Proxy over an array was not a replacer array, a string gap was not cut to ten units, and a Number/String wrapper gap was ignored | the PropertyList takes only String/Number elements (or their wrappers), once each, read with `[[Get]]`; the gap unwraps a wrapper, keeps ten code units of a string, and follows V8 for a number — any value above zero breaks lines, so `0.5` gives line breaks with no indent (`parity-scripts/data/32_json_stringify_list_gap.js`) |
| `Function.prototype.call.call(1)` reported `Function.prototype.call.call is not a function`, a borrowed `apply`/`bind` on a non-function `apply is not a function`, a `null` receiver of `call`/`apply` was named `undefined`, and `Function.prototype()` threw `Function.prototype is not a function` | each method's `IsCallable(this)` failure in V8's wording — `Function.prototype.call was called on 1, which is a number and not a function`, `Bind must be called on a function`, `Function.prototype.toString requires that 'this' be a Function` — and `Function.prototype` called as a member returns `undefined` (`parity-scripts/lang/25_function_proto_receivers.js`) |
| `Iterator.concat` was absent; `return()` on a `flatMap` helper left the inner iterator in flight open; `Iterator.from` was enumerable; `Object.getOwnPropertyNames` of `Iterator`, `Buffer`, `URL` and `EventEmitter` omitted `length`/`name`/`prototype`, and `Promise` listed its statics out of V8 order | `Iterator.concat` validates every item first (an object with a callable `Symbol.iterator`, in V8's wording), opens each lazily and passes values through; `return()` closes the inner iterator then the source; an ES constructor's statics are non-enumerable; a constructor namespace lists `length`, `name`, `prototype` first (`parity-scripts/async/31_iterator_concat.js`) |
| `console.table` CENTRED every cell where node 26 left-justifies, printed a Map, a Set or a collection iterator with `console.log`, ignored the table's inspect options (`[Object]` past two keys, three array items), measured width in code points (a CJK cell misaligned), accepted a non-array `properties`, and printed `properties` too for a primitive | a port of node's `Console.prototype.table` and `cli_table`: Map/Set and their iterators (read without consuming, a Set entries iterator flattened as V8 previews it), sparse columns in `ObjectKeys` order, `getStringWidth`'s East Asian and zero-width ranges, `ERR_INVALID_ARG_TYPE` for `properties` (`parity-scripts/stdlib/44_console_table.js`) |
| a failed call named its callee by VALUE or method name for most expression shapes: `[1][0]()` reported `0 is not a function`, `(n + 1)()` `1`, `(() => 1)()()` `1`, `(function(){}).x()` `x`, `` `x`() `` `x`, and `o["has space"]()` printed bracketed | the callee is printed from source the way V8's `CallPrinter` does — `[1,n,"q"][0]`, `(n + 1)`, `(-n)`, `(n++)`, `/re/g`, `"x"`, `o.a.has space`, an assignment by its target, and `(intermediate value)` for function, class, `new`, BigInt, conditional and parenthesized optional-chain callees (`parity-scripts/lang/26_callee_text_shapes.js`) |

## FIXED in round 13 — verified against node v26.10.0

| was | now |
| --- | --- |
| `delete f()` never called `f`, and `delete o?.a.b` with a nullish `o` threw `TypeError` | a non-Reference operand is evaluated and the result is `true`; a short-circuiting optional chain makes the whole `delete` `true` (`parity-scripts/lang/37_delete_operand_eval.js`) |
| error instances listed `message` before `stack`, and `AggregateError` put `errors` before `cause` | own keys follow V8: `stack`, then `message`, `cause`, `errors`; a Node JS-layer coded error lists `code` before `message`, a native-layer one after it (`parity-scripts/objects/20_error_own_key_order.js`) |
| `Buffer.from(5)` threw an unbracketed `TypeError: The first argument …` | it is the JS-layer `ERR_INVALID_ARG_TYPE`, so `String(err)` reads `TypeError [ERR_INVALID_ARG_TYPE]: …` (`parity-scripts/stdlib/45_buffer_from_invalid_arg.js`) |
| `util.inspect` of an error printed a frameless stack bare, never showed `[cause]` or `[errors]`, kept a multi-line stack's extra keys on one line, did not re-indent a nested stack, and printed an empty `stack` as nothing | port of node's `formatError`: `[Error: x]` brackets, hidden `[cause]`/`[errors]` keys, `message`/`name` dropped when the stack shows them, the multi-line brace form after a multi-line stack, nested re-indentation, and the `Error.prototype.toString` fallback for a falsy stack; `DOMException` captures frames like the `new Error()` node builds it on (`parity-scripts/objects/21_inspect_error_shapes.js`) |
| `Promise.any([])` never settled, and its `AggregateError` carried the frames of whatever script was running | an empty iterable rejects at once; the error's `stack` is the header alone, as V8 builds it inside the builtin, so it inspects as `[AggregateError: All promises were rejected] { [errors]: […] }` (`parity-scripts/async/32_promise_any_rejection.js`) |
| `String(proxy)` read `toString` through the `get` trap twice | `OrdinaryToPrimitive` reads each candidate once and calls what it read (`parity-scripts/objects/22_proxy_to_primitive_get_once.js`) |
| an array's own named property never shadowed `Array.prototype` (`a.join = f; a.join()` ran the builtin), `Object.defineProperty(arr, 'foo', …)` stored nothing, `arr.hasOwnProperty('foo')` was `false`, and `Array.prototype.toString` ignored `join` | own properties win over the prototype on read and call; `defineProperty` writes them; `toString` is 23.1.3.36 — `Get(O, "join")`, call it, else `Object.prototype.toString` — for arrays, subclasses and array-likes (`parity-scripts/objects/23_array_own_props_shadow.js`) |
| spread / `Object.assign` / `Object.entries` on a Proxy asked every descriptor before reading any value; `JSON.stringify` of an array proxy went through `Symbol.iterator` and the `has` trap | one key at a time: descriptor, then `get`; `JSON.stringify` takes every descriptor first and serializes an array proxy by `length` + index reads alone (`parity-scripts/objects/24_proxy_copy_trap_order.js`) |
| `[].concat(arrayProxy)` appended the proxy as one element; a spread array-like turned a missing index into `undefined` and swallowed a throwing getter | `IsArray` sees through the proxy; each index is `HasProperty`-then-`Get`, so holes stay holes and getter errors propagate (`parity-scripts/objects/25_concat_spreadable.js`) |

## FIXED in round 14 — verified against node v26.10.0

| was | now |
| --- | --- |
| a `for-of` / spread / destructuring over an array Proxy asked `has` before every `get`, read `length` once and drained the proxy up front; `Array.prototype.values.call(arrayLike)` snapshotted through `has` too | the array iterator is live over any receiver: each step is `LengthOfArrayLike` then `Get(O, i)` through the traps (23.1.5.1), and destructuring takes only the steps it binds (`parity-scripts/objects/26_array_iterator_generic_receiver.js`) |
| `Date.prototype[Symbol.toPrimitive].call(proxyOrPlainObject, hint)` threw the Date brand error, an invalid hint on a real Date was ignored, and the default hint called the built-in `toString` instead of reading it | the method is generic: any object receiver, `Invalid hint: …` for anything but `string`/`default`/`number`, then `OrdinaryToPrimitive` through `[[Get]]` (`parity-scripts/objects/27_date_to_primitive_generic.js`) |
| `Cannot find module` errors had no `Require stack:` lines and no `requireStack` property | the message lists the requiring module and each module that first loaded the one before it (node's `moduleParentCache`), and the error's own keys are `code`, `requireStack` — for `require`, `require.resolve` and a `createRequire` require alike (`parity-scripts/stdlib/46_require_stack.js`) |
| an `AssertionError` listed its own names as `generatedMessage, code, …, diff, name, message, stack` | V8's order: `stack`, `message`, `generatedMessage`, `name`, then the enumerable rest (`parity-scripts/stdlib/47_assertion_error_own_keys.js`) |
| a string, `matchAll`, Buffer/typed-array, `URLSearchParams`, `Headers`, `FormData` or `MIMEParams` iterator branded `[object Object]`, read `Symbol.toStringTag` as `undefined`, and `util.inspect` printed `undefined` | each records its brand (`String Iterator`, `RegExp String Iterator`, `Array Iterator`, `URLSearchParams Iterator`, `Headers Iterator`, `FormData Iterator`, `Generator`); inspect prints `Object [<brand>] {}`, or for a `URLSearchParams` iterator what it has left (`parity-scripts/objects/28_builtin_iterator_brands.js`) |
| `Map.prototype[Symbol.iterator]`, `Set.prototype[Symbol.iterator]` and `Set.prototype.keys` called on a wrong receiver reported `Method Map.prototype.@@iterator …` / `Set.prototype.keys …`, and `String.prototype[Symbol.iterator].call(null)` named `String.prototype.@@iterator` | the slots that hold `entries` / `values` brand-check under those names, and the string iterator says `String.prototype[Symbol.iterator] called on null or undefined` (`parity-scripts/objects/29_builtin_alias_method_names.js`) |
| `RegExp.prototype.toString.call(RegExp.prototype)` overflowed the stack and aborted; `RegExp.prototype.test`/`toString` on a non-RegExp object reported `test is not a function`; `re.test` ignored an own or patched `exec`, and converted its argument without calling a user `toString` | `test` runs `RegExpExec` (a non-built-in `exec` read with `[[Get]]` is called and must return an object or null), `toString` reads `source` and `flags`, `exec`/`compile` brand-check with V8's wording (`parity-scripts/objects/30_regexp_generic_methods.js`) |
| `'s'.replaceAll(obj, …)` / `'s'.matchAll(obj)` with an `obj` that declares itself a regexp through `Symbol.match` ignored its `flags` (replaceAll always threw "non-global", matchAll never checked) | `IsRegExp` arguments have `flags` read with `[[Get]]`: a nullish one and a missing `g` are each V8's TypeError, checked before the protocol method runs (`parity-scripts/objects/31_replaceall_matchall_flags.js`) |
| no Proxy trap result was checked against its target beyond a few `get`/`set`/`has`/`ownKeys` cases, and those messages lacked V8's detail; `getOwnPropertyDescriptor` returned the trap's raw object; a `set` forwarded through `Reflect.set` redefined an existing property with a full descriptor; `Array.isArray` / `concat` saw through a revoked proxy | every 10.5.x invariant with V8's wording, the completed descriptor, `{ value }` alone for an existing property (10.1.9.2 step 3.d.iii), and `IsArray` / `IsConcatSpreadable` throw on a revoked proxy (`parity-scripts/objects/32_proxy_invariants.js`) |
| an iterator whose `next` returned a primitive HUNG `for-of`, `for await`, spread, destructuring and every iterable-taking builtin (`done` read as `undefined` forever); `for await` over a `Symbol.asyncIterator` returning a primitive said `next is not a function` | `IteratorNext` refuses a non-object result with `Iterator result X is not an object` — for an async iterator once its promise settles — and a primitive from `Symbol.asyncIterator` is `Result of the Symbol.asyncIterator method is not an object` (`parity-scripts/async/33_iterator_result_not_object.js`) |

## Still open — found in round 7

| gap | node v26.7.0 | node-js |
| --- | --- | --- |
| recursion depth before `RangeError` | 9901 for `function f(){f()}` | ~2400 in a debug build — the floor is a STACK BUDGET, not a frame count, so the number moves with frame size (release reaches far more). Both throw; only the depth differs |
| `new Array(4294967295)` | `4294967295` (holes are lazy) | killed at 10s — a dense `Vec` cannot hold 2^32-1 elements. The LENGTH is legal, so the spec check above lets it through; this is the documented dense-array model, not a missing validation |
| `JSON.stringify` of a 20 000-deep object | prints promptly | killed at 60s (5 000 deep completes) |
| `async function f(){ return f() }; f()` | `RangeError: Maximum call stack size exceeded` | hangs — each call starts a coroutine and returns a promise, so the recursion is an unbounded MICROTASK chain rather than stack growth, and the stack guard never sees it |
| `new o.m()` where `o.m` is a `function*` | message names the callee's SOURCE TEXT (`o.m is not a constructor`) | names it by function NAME (`m is not a constructor`) — the class, `.name` and catchability all match |
| `eval('await 1')` (FIXED — the same message as node at 0.1.14, re-measured against node v26.11.1) | `SyntaxError: await is only valid in async functions …` | was `SyntaxError: expected ';' but found Num(1.0) (line 1)` |
| `Object.getPrototypeOf("ab"[Symbol.iterator]())` (found in round 10; the BRAND was fixed in round 14) | `%StringIteratorPrototype%`, whose only own key is `next` | the shared iterator prototype carrying the helper methods, so `Object.getOwnPropertyNames` of it lists `constructor`, `map`, `filter`, … and `typeof proto.next` is `undefined` — likewise for the other snapshot iterators |
| `Atomics` (found in round 10) | the namespace object: `typeof Atomics` is `object`, `String(Atomics)` is `[object Atomics]` | absent: `typeof Atomics` is `undefined` and a reference is `ReferenceError: Atomics is not defined` |

## Still open — found by the round-5 doc audit, not yet fixed

Each of these was verified against node v26.7.0 and is a real divergence; none
is claimed fixed anywhere in this file.

| gap | node v26.7.0 | node-js |
| --- | --- | --- |
| `Buffer.alloc(2**40)` | returns promptly (the allocation is lazy) | hangs — killed at 8s, materialising a 1 TiB byte vector |

## Partial / simplified semantics (runs, but not byte-identical to node in edge
cases the fuzzer is scoped away from)

- **The ENTRY script is not wrapped in the CommonJS wrapper.** A `require`d
  module is (`module.rs:315`), and there `__filename`/`__dirname`/`module`/
  `exports`/`arguments` all match Node down to `arguments.length === 5`. In the
  file passed on the command line `__filename`, `__dirname`, `module`, `exports`
  and `require` are bound (and `this === module.exports`), but top-level
  `arguments` is a `ReferenceError` where Node reads its 5 wrapper arguments.

- **`util.inspect` does not see a `Symbol.toStringTag` GETTER.** An inherited
  DATA property renders as the `Ctor [Tag] ` prefix, but
  `class C { get [Symbol.toStringTag]() { return 'Cee' } }` prints `C { … }`
  where Node prints `C [Cee] { … }`. `inspect` runs under the host's `RefCell`
  borrow and invoking the getter would re-enter the VM.
  `Object.prototype.toString.call(x)` DOES run the getter and reports
  `[object Cee]` — that path is not inside the borrow.

- **A `Timeout`/`Immediate` handle has no reachable prototype object and no own
  `Symbol.toPrimitive`.** The handle's methods dispatch through the native
  `instance_call` table rather than sitting on a real prototype, so
  `Object.getOwnPropertyNames(Object.getPrototypeOf(t))` is empty where Node
  lists `constructor,refresh,unref,ref,hasRef,close`. Calling the methods,
  `t.constructor.name`, and coercion (`String(t)`/`Number(t)` → the timer id,
  via `valueOf`/`toString` rather than Node's own `Symbol.toPrimitive`) all
  behave correctly; only reflection over the prototype differs. This is the
  general native-instance shape, not a timer-specific one — `URL` reports the
  same empty prototype, while `Buffer` has a real linked one.

- **`ref`/`unref` on a socket or server do not change loop liveness.**
  `socket.ref`/`unref` are accepted no-ops, and `server.ref`/`unref` are absent
  entirely (`server.unref()` throws `TypeError: server.unref is not a
  function`), so a program that unrefs its listener keeps the process alive
  where Node exits. Timers do honor the handle bit; sockets and servers do not.
  Fixing this needs more than adding the methods: `open_handles` is a bare
  counter with no per-object identity, so an `unref` cannot tell whether the
  handle it would decrement is still open, and an `unref` after a `close` would
  consume some *other* handle's count and drop the loop early — turning a
  hang into the worse failure of a live server exiting silently. It needs
  per-handle identity (each socket/server owning a token it can release at most
  once), which is a change to the handle model rather than to these methods.

## Fixed since the initial parity sweep (previously divergences, now correct)

Recorded so the same gaps are not "re-discovered" as regressions. All verified
against `node v26.5.0`:

- **Number → string exponential threshold.** `(1e21).toString() === "1e+21"`,
  `(1e-7).toString() === "1e-7"` per the ECMAScript Number::toString layout.
- **`x / 0` division.** `1/0 === Infinity`, `0/0 === NaN` (fusevm's native `Op::Div`
  returns `Undef` for a zero divisor, so `/` lowers to a node-js builtin).
- **`+` operand coercion (`ToPrimitive`).** `[1,2,3] + 3 === "1,2,33"`,
  `{} + [] === "[object Object]"`; a user `toString`/`valueOf` is now invoked by
  `String(x)` / template interpolation / object keys.
- **`==` loose equality.** Abstract Equality with `ToPrimitive`.
- **`Number.prototype.toFixed`/`toPrecision`/`toExponential`** — round half away
  from zero on the exact value, preserve the sign of a zero result, keep full
  precision at large magnitudes, and throw the spec `RangeError` outside the
  0..100 / 1..100 argument ranges.
- **`JSON.stringify` honors `toJSON`** — user methods, class methods, and the
  native `Date`/`Buffer`/`URL` accessors, applied before serialization. A
  self-referential value throws `TypeError: Converting circular structure to
  JSON` instead of overflowing the stack.
- **Optional call `f?.()`** — short-circuits to `undefined` on a nullish callee
  without evaluating the arguments, keeping the receiver for `obj.m?.()`.
- **Named function expressions** — `const f = function fact(n) { … fact(n-1) … }`
  binds its own name inside the body.
- **Private brand checks** — `#field in obj`.
- **Thrown-error identity across coroutines** — a `throw` inside an `async`
  function or generator body reaches `.catch`/`catch` as the ORIGINAL error
  object (it used to be rebuilt from a string, losing the subclass).
- **`Math.hypot`** — scaled algorithm matching V8's last-ULP result.
- **`Math.round`** preserves negative zero.
- **`String.prototype.slice`/`substr`** — reversed bounds yield the empty string;
  `substr` handles a negative start.
- **`parseFloat`** parses `Infinity` / `-Infinity`.
- **`Number.prototype.toString(radix)` for a non-integer receiver.** Fractional
  digits are now emitted in the target radix (V8's `DoubleToRadixCString` port,
  round-half-to-even with ULP-sized termination): `(3.5).toString(2) === "11.1"`,
  `(255.5).toString(16) === "ff.8"`; integer receivers unaffected.
- **`Object.create(null)` under `instanceof Object`.** An explicit null-prototype
  object (via `Object.create(null)` or `Object.setPrototypeOf(o, null)`) is now
  tracked distinctly from a bare `{}`, so `Object.create(null) instanceof Object`
  is `false` while `({}) instanceof Object` stays `true`.
- **ES2023 change-by-copy Array methods.** `toSorted`/`toReversed`/`toSpliced`/
  `with` return a new array leaving the receiver unchanged; `with` throws
  `RangeError: Invalid index : <i>` on an out-of-range index.
- **Integer-key property ordering (`OrdinaryOwnPropertyKeys`).** Own array-index
  keys now enumerate in ascending numeric order before insertion-ordered string
  keys, consistently across `Object.keys`/`values`/`entries`,
  `getOwnPropertyNames`, `for-in`, spread `{...o}`, `Object.assign`, `JSON.parse`
  results, and `JSON.stringify`. `2^32-1` and non-canonical numeric strings
  (leading zero, sign, fraction) stay string keys.
- **Object `console.log` multiline `breakLength` wrapping.** A single-line object
  wider than 80 columns now wraps one property per line like arrays already did,
  including the constructor / `[Object: null prototype]` tag in the width
  calculation. `>6`-element arrays nested inside objects also render at the
  correct indentation.
- **`instanceof` for native-tagged instances.** A `WeakRef`, `FinalizationRegistry`,
  `TextEncoder`, `TextDecoder`, etc. is now an instance of the builtin whose name
  matches its hidden `@@native` tag (`new WeakRef({}) instanceof WeakRef` is
  `true`), and `Object.prototype.toString.call(x)` brands each of them
  (`[object WeakRef]`, `[object URL]`, `[object URLSearchParams]`, …). Only the
  `@@native` tags that carry a real `Symbol.toStringTag` in Node are listed —
  `EventEmitter`, `Server`, `Hash`, `Readable` and friends are plain classes
  with no tag, so they stay `[object Object]` as they do in Node.
- **`FinalizationRegistry`** — constructor requires a callable; `register(target,
  held[, token])` and `unregister(token)` enforce their `TypeError`s and
  `unregister` returns the correct boolean. Cleanup callbacks never fire because
  the heap holds every value strongly (a spec-permitted approximation, same basis
  as `WeakRef`).
- **`ToPrimitive` (7.1.1) is real, so a user `valueOf` actually runs.** Every
  conversion site — `+`, `- * / % **`, the relational operators, `==` against a
  primitive, `ToNumber` (unary `+`/`~`, `Number(x)`), the bitwise operators,
  `ToPropertyKey` (`obj[keyObject]`) and `Array.prototype.join`/`toString` —
  converts an object through `ToPrimitive` with the right hint before doing
  anything else. It used to read the raw internal string form instead, so
  `{valueOf(){return 7}} + 1` was `"[object Object]1"`, `+obj` was `NaN`, and
  `obj == 7` was `false`.
  - `Symbol.toPrimitive` is honored and takes precedence over
    `valueOf`/`toString`.
  - `Date` overrides the DEFAULT hint to `"string"` (21.4.4.45), so `date + 1`
    concatenates while `date - 0` is arithmetic. `Date.prototype.valueOf` also
    reaches the Date dispatcher now: it was shadowed by
    `Object.prototype.valueOf` and returned the Date object, which is why `+d`
    and `d - 0` were `NaN`.
  - An object with no reachable `toString`/`valueOf` (`Object.create(null)`)
    throws the spec `TypeError: Cannot convert object to primitive value`
    instead of silently producing `"[object Object]"`; `toString`/`valueOf` on
    a null-prototype object read as `undefined`.
  - The conversion has to happen OUTSIDE the host's `RefCell` borrow (calling a
    JS `valueOf` re-enters the VM), so it lives in `host::to_primitive` /
    `to_number_value` / `to_property_key` and the ops call those before entering
    `JsHost::arith`.
- **Well-known symbols and symbol-keyed properties.** `Symbol.toPrimitive`,
  `Symbol.toStringTag` and `Symbol.hasInstance` exist alongside
  `Symbol.iterator`/`asyncIterator` — and only those five, because those are the
  ones node-js acts on (a symbol that read back while the operator it names
  ignored it would be a silent fake). Their description is now the ECMAScript
  name, so
  `String(Symbol.iterator)` is `Symbol(Symbol.iterator)`; identity is tracked by
  symbol id, so `Symbol.for('Symbol.iterator')` and `Symbol('Symbol.iterator')`
  stay distinct from the well-known one.
  - `Symbol.toStringTag` (own or inherited, data property or getter) replaces
    the builtin brand in `Object.prototype.toString`, and `function*` /
    `async function` / `async function*` / a suspended (async) generator /
    `Math` / `JSON` / `Reflect` all brand as themselves.
  - `Object.getOwnPropertySymbols` exists, `Reflect.ownKeys` lists the symbol
    keys after the string keys, and object spread / `Object.assign` copy own
    enumerable symbol-keyed properties (`CopyDataProperties`, 7.3.25) — they
    used to drop them. `Object.keys`/`for-in`/`JSON.stringify` still skip them,
    as they must.
- **An arrow function no longer shadows the enclosing `arguments`.**
  `FunctionDeclarationInstantiation` (10.2.11) creates the `arguments` binding
  only for a non-arrow function, so `arguments` inside an arrow resolves
  lexically. node-js bound a fresh empty one in every call frame, which made
  `function f() { const g = () => [...arguments]; return g(); }` see zero
  arguments (`host.rs`, `bind_params`).
- **`util.inspect` symbol keys, tag prefix, constructor prefix and quoting.**
  An own enumerable symbol-keyed property renders as `Symbol(desc): value`; an
  INHERITED `Symbol.toStringTag` renders as the `Ctor [Tag] ` prefix (an own
  enumerable one does not, since it is already listed as a property — V8 does
  the same to avoid printing it twice). The constructor prefix now also covers
  `function F(){}` instances (`F { y: 2 }`), found by walking the prototype
  chain for an own `constructor` the way V8's `getConstructorName` does. String
  quoting is a port of Node's `strEscape`: single quotes normally, double when
  the string contains a `'` but no `"`, a backtick when it contains both, and
  the C0 controls escape through Node's `meta` table (`\n`/`\t`/`\b`/`\f`/`\r`
  short forms, `\x0B`/`\x00`/`\x7F` uppercase hex otherwise).

- **Timers keep the process alive (`ref`/`unref` handle counting).** Verified
  against `node v26.7.0`. `setInterval` used to fire exactly ONCE and then let
  the loop drain, so `setInterval(fn, 1000)` exited immediately where real node
  runs until killed — a poller or heartbeat silently did nothing instead of
  failing loudly. An interval now re-arms itself (before invoking its callback,
  so a `clearInterval` from *inside* the callback still cancels it) and, being a
  referenced handle, holds the loop open exactly as in Node. The loop stays
  alive while a microtask, an open handle, or a *referenced* timer is pending;
  an unref'd timer still fires while something else holds the loop open but
  never holds it by itself. A pending interval also forces the real-clock
  regime — on the virtual clock, where time never advances, it would re-fire at
  the same instant forever and starve every longer-delay timer behind it.
  `setTimeout`/`setInterval` now return a `Timeout` and `setImmediate` an
  `Immediate`, carrying `ref`/`unref`/`hasRef`/`refresh`/`close`; both coerce to
  their integer timer id, so code that stored the previously returned number
  still clears correctly. The absent `clearImmediate` global was added.

- **An array's and a function's non-index own properties are real own
  properties.** Verified against `node v26.7.0`. Those keys (`arr.foo`,
  `arr[sym]`, a `str.match()` result's `index`/`input`/`groups`, anything
  assigned to a function) live in node-js's fn-prop side table rather than in an
  object property map, and every reflection path read only the property map — so
  `Object.keys`, `Object.entries`, `Object.getOwnPropertyNames`,
  `Object.getOwnPropertyDescriptor(s)`, `Reflect.ownKeys`,
  `Object.getOwnPropertySymbols`, object spread, `Object.assign`, `for-in`, the
  `in` operator and `delete` all behaved as though the property did not exist,
  and `console.log` dropped it. All of them now read the side table.
  - `Object.getOwnPropertyNames(arr)` reports the indices, then the exotic
    `length`, then the string keys — `OrdinaryOwnPropertyKeys` order, which is
    also where `length` sits in Node (it used to be appended last).
  - An array's `length` is now the array exotic's own property (10.4.2):
    writable, non-enumerable, non-configurable, so `delete a.length` reports
    `false` and its descriptor matches Node's.
  - A function's exotic `length`/`name`/`prototype` and a class's methods are
    non-enumerable, so `Object.keys(fn)` is exactly what a script assigned while
    `getOwnPropertyNames(fn)` reports `length,name,prototype,…` as V8 orders it.
  - `util.inspect` renders both halves: `[ 1, foo: 'bar', Symbol(k): 5 ]` for an
    array, `[Function: f] { z: 1 }` and `[class C] { x: 1 }` for a callable. An
    anonymous function expression also inspects under its INFERRED name
    (`const f = function(){}` → `[Function: f]`); inspect read the raw FuncDef
    name and printed `[Function (anonymous)]`.

- **`delete o[k]` keyed through `String(k)` instead of ToPropertyKey.**
  `delete o[Symbol('k')]` deleted a property literally named `"Symbol(k)"` and
  left the symbol-keyed one in place; an object with a `Symbol.toPrimitive` /
  `valueOf` key never reached its conversion. The read and the write already
  went through ToPropertyKey (7.1.19); `delete` now does too, and
  `Reflect.deleteProperty` shares the same `[[Delete]]` implementation instead
  of its own array-blind copy.

- **Only a constructor owns a `prototype` property.** MakeConstructor (10.2.5)
  runs for an ordinary function definition and for every generator; an arrow, a
  MethodDefinition (`{ m(){} }`, a class method/accessor) and an async function
  are not constructors. node-js materialised a `prototype` object on first read
  for ANY function, so `({m(){}}).m.prototype` was an object where Node has
  `undefined`. A new `FuncDef.is_method` flag (set by the parser for object
  methods/accessors and by the compiler for class members) drives it, and the
  bytecode-cache SCHEMA is bumped so no v5 blob replays the old shape.

- **A class body installs its methods before its static fields.**
  ClassDefinitionEvaluation (15.7.14) evaluates methods and accessors with the
  class body and runs the static-field initializers afterwards (step 32).
  node-js emitted members in source order, so `class C { static x = 1; static
  m(){} }` reported own keys `x,m` where Node reports `m,x`.

- **A match result's `groups` is a null-prototype object.** 22.2.7.2 builds it
  with `OrdinaryObjectCreate(null)`, so `m.groups instanceof Object` is `false`
  and `console.log(m)` tags it `[Object: null prototype] { … }`. It was an
  ordinary object.

- **A tagged template's `raw` is a frozen, non-enumerable own property.**
  GetTemplateObject (13.2.8.4) defines it non-writable, non-enumerable and
  non-configurable. It was an ordinary enumerable property, which put it in
  `Object.keys(strings)`.

- **A builtin namespace enumerated its keys but not their values.**
  `own_enum_entries` reads a property map, and a namespace (`require('path')`,
  `Buffer`) has none — its members are resolved on demand by
  `builtins::namespace_property`, which re-enters the host and so cannot run
  under that borrow. Every value therefore came back `undefined` while the keys
  came back right, so `{...require('path')}.join` and
  `Object.assign({}, require('buffer')).Buffer` were `undefined` where node
  v26.7.0 gives functions. `Object.keys`/`values`/`entries` were unaffected
  (they resolve through `builtins`, not through the borrow), which is why the
  gap survived: two enumeration paths, only one of them value-less.
  `host::own_enum_entries_deep` now resolves a namespace's values the same way a
  property read does.

- **`require('stream/web')` enumerated no keys at all.** `stdlib::resolve` maps
  the specifier onto the `stream/web` namespace, but `namespace_keys` is built
  from `namespace_methods` ∪ `namespace_ctors` and the module exports nothing
  but classes (`stream_web::METHODS` is empty) — so neither table backed it.
  `Object.keys(require('stream/web')).length` was 0 against node v26.7.0's 18,
  even though `require('stream/web').ReadableStream` resolved fine.
  `namespace_ctors` now returns `stream_web::CLASSES`, node's 18 members in
  its order (`ReadableStreamTee` included since the round-22 port).

- **NamedEvaluation runs at every site the grammar calls for it.** 10.2.9
  SetFunctionName used to fire only for a `const`/`let`/`var` declarator and a
  named function expression, so a function defined anywhere else kept `.name ===
  ""`. It now also fires for assignment to an identifier (`h = function(){}`),
  every object property definition — `key: value`, concise method, and
  `get`/`set` accessor, which carry the `get `/`set ` prefix — class fields
  static and instance, class accessors, parameter defaults and destructuring
  defaults. A COMPUTED key resolves at run time through the new `NAMED_EVAL`
  builtin, so `{ [k]: () => {} }` is named after the key's value and a symbol
  key gives `[description]`. It is applied from the SYNTAX, never from the
  value: `const anon = (0, function(){}); ({ m: anon }).m.name` stays `""` in
  node v26.7.0, and renaming by value would rewrite `.name` on a function the
  program still holds under another binding.

  Two sites remain unnamed. A computed ACCESSOR key (`{ get [k](){} }`) is the
  one member position whose key is no longer reachable on the stack when the
  function is pushed — `kind` sits between them — so it keeps the empty name.
  And logical assignment (`h ||= function(){}`, which node names `h`) is parsed
  by desugaring to `h = h || function(){}`, a form node deliberately leaves
  unnamed; the two are indistinguishable in the AST, so naming it would trade
  one divergence for another.

- **A class name is bound inside its own body.** 15.7.14 steps 8-17 evaluate a
  class body in its own environment holding an immutable binding for the class
  name, initialized to the class itself before the static-field initializers of
  step 32. node-js had no such environment: the only binding was the outer one a
  class DECLARATION installs after the body has already run, and a class
  EXPRESSION never gets one at all, so `class C { static x = C.m(); static
  m(){return 5} }` and `const K = class Inner { static self = Inner.name }` both
  threw `ReferenceError`. The binding does not leak outward — `typeof Inner` is
  still `undefined` outside the expression.

## FIXED — the parity sweep against node v26.7.0 (`JSON` hooks, `%d`/`%i`/`%f`, cycles, `Symbol.hasInstance`, `static {}`)

Each row was found by running the same source through `/opt/homebrew/bin/node`
v26.7.0 and the built `node-js` and byte-diffing stdout, stderr and exit status.
All are now byte-identical and are pinned by `tests/es_parity.rs` plus the
`parity-scripts/` corpus (`data/23_json_replacer.js`, `data/24_json_tojson.js`,
`data/25_math_bigint_iso_years.js`, `stdlib/27_format_numeric_directives.js`,
`objects/05_inspect_cycles.js`, `objects/06_has_instance.js`,
`lang/29_static_blocks.js`).

| case | node v26.7.0 | node-js before |
| --- | --- | --- |
| `JSON.stringify({a:1,b:2},(k,v)=>v*2)` | `{"a":2,"b":4}` | `{"a":1,"b":2}` — a callable second argument was ignored entirely |
| `JSON.stringify({a:1,b:2},(k,v)=>k==='b'?undefined:v)` | `{"a":1}` | `{"a":1,"b":2}` |
| `JSON.stringify(5,(k,v)=>v*2)` | `10` | `5` — the top-level `("", value)` call never happened |
| `JSON.stringify({a:{toJSON(k){return 'K:'+k}}})` | `{"a":"K:a"}` | `{"a":"K:undefined"}` — `toJSON` was called with no arguments |
| `JSON.stringify({toJSON(){return {toJSON(){return 1}}}})` | `{}` | `1` — `toJSON` was re-applied to its own result |
| `console.log(c)` for `c={a:1}; c.c=c` | `<ref *1> { a: 1, c: [Circular *1] }` | `{ a: 1, c: { a: 1, c: { a: 1, c: [Object] } } }` |
| `util.format('%d', 1.7)` | `1.7` | `1` — `%d` is `Number(x)`, not a truncation |
| `util.format('%i', '3.9abc')` | `3` | `NaN` — `%i` is `parseInt(x, 10)` |
| `util.format('%f', '1.5x')` | `1.5` | `NaN` — `%f` is `parseFloat(x)` |
| `util.format('%d', Infinity)` | `Infinity` | `9223372036854775807` — the truncation saturated `i64` |
| `util.format('%d', 10n)` | `10n` | `10` |
| `Number.MIN_VALUE` | `5e-324` | `2.2250738585072014e-308` — the smallest NORMAL double, not the smallest subnormal |
| `2 instanceof Even` for `class Even { static [Symbol.hasInstance](n){return n%2===0} }` | `true` | `false` — `Symbol.hasInstance` did not exist and `instanceof` never consulted it |
| `class A { static { A.tag = 1 } }` | runs | `SyntaxError: bad member key Punct("{")` — the whole script failed to parse |
| `Math.max(1n)` | `TypeError: Cannot convert a BigInt value to a number` | `1` — the argument reader took the BigInt's magnitude |
| `new Date(8.64e15).toISOString()` | `+275760-09-13T00:00:00.000Z` | `275760-09-13T00:00:00.000Z` |
| `new Date(Date.UTC(-1,0,1)).toISOString()` | `-000001-01-01T00:00:00.000Z` | `-001-01-01T00:00:00.000Z` |

Still open from the same sweep, each needing substrate that does not exist yet:

| case | node v26.7.0 | node-js |
| --- | --- | --- |
| `new DataView(buf)` | a view | `ReferenceError: DataView is not defined` (already listed above) |
| `console.log([,1,,2])` | `[ <1 empty item>, 1, <1 empty item>, 2 ]` | `[ undefined, 1, undefined, 2 ]` — the dense-array model has no HOLE, so `0 in [,1]` also reads `true` |
| `'café'.normalize('NFC').length` | `4` | `5` — `normalize` is the documented identity (no Unicode normalization tables) |

## Proxy

`Proxy` is implemented, with all thirteen traps and `Proxy.revocable`. It is a
real heap variant (`JsObj::Proxy`), not an object with hidden slots, because
`typeof`, callability and constructability all have to answer from the TARGET
while every property operation answers from the HANDLER — a shape no property
map can carry. `src/proxy.rs` is the single place the diversion happens; the
funnels the rest of the runtime already routed through call into it first.

| trap | reached through |
| --- | --- |
| `get` | `p.k`, `p[k]`, `Reflect.get`, a proxy used as a PROTOTYPE (the child is the trap's `receiver`) |
| `set` | `p.k = v`, `p[k] = v`, `Reflect.set` |
| `has` | `k in p`, `Reflect.has` |
| `deleteProperty` | `delete p.k`, `delete p[k]`, `Reflect.deleteProperty` |
| `ownKeys` | `Object.keys`/`values`/`entries`, `Object.getOwnPropertyNames`/`Symbols`, `Reflect.ownKeys`, `for-in`, object spread, `Object.assign`, `JSON.stringify` |
| `getOwnPropertyDescriptor` | `Object.getOwnPropertyDescriptor(s)`, `Object.prototype.hasOwnProperty`, and the enumerability filter in front of `Object.keys` / `for-in` |
| `defineProperty` | `Object.defineProperty`/`defineProperties`, `Reflect.defineProperty` |
| `getPrototypeOf` | `Object.getPrototypeOf`, `Reflect.getPrototypeOf`, `instanceof` |
| `setPrototypeOf` | `Object.setPrototypeOf`, `Reflect.setPrototypeOf` |
| `isExtensible` | `Object.isExtensible`, `Reflect.isExtensible` |
| `preventExtensions` | `Object.preventExtensions`, `Reflect.preventExtensions` |
| `apply` | `p(…)`, `p.call`/`.apply`/`.bind`, `Reflect.apply` |
| `construct` | `new p(…)`, `Reflect.construct`, `super(…)` from a class that extends the proxy |

`Reflect.get(target, key, receiver)` now honors its third argument — a getter
runs with the RECEIVER as `this`, which is what makes the standard
`get(t, k, r) { return Reflect.get(t, k, r) }` membrane forward correctly when
the proxy is a prototype.

Iteration deserves a note. `Array.prototype[Symbol.iterator]` is generic: it
reads `length` and then each index through `[[Get]]`. node-js models it as a
thunk BOUND to the array it was read off, which read through a proxy would walk
the target and ignore every answer the `get` trap gave. An array-backed proxy
still holding that default therefore gets the generic array iterator over the
PROXY: each step re-reads `length` and then the index through `[[Get]]`, never
`has`, so `[...new Proxy([1,2,3], { get: (t,k) => k === 'length' ? 2 : t[k] })]`
is `[1, 2]` as in Node, a `for-of` body runs between steps, and `const [a, b] =
proxy` takes two steps rather than draining it. A user-installed
`Symbol.iterator` is an ordinary function and is called with the proxy as `this`.

The same "generic method modeled as a bound thunk" correction applies to
`Function.prototype.call`/`apply`/`bind`/`toString` and to the reflective
`Object.prototype` methods (`hasOwnProperty`, `propertyIsEnumerable`,
`isPrototypeOf`): read off a proxy they resolve to a thunk bound to the TARGET,
so each is re-dispatched against the proxy. `pf.call(1, 2)` therefore reaches the
`apply` trap, `p.hasOwnProperty(k)` reaches the descriptor trap, and
`String(new Proxy(function f(){}, {}))` is `function () { [native code] }` —
V8 refuses to expose a proxy's target through `Function.prototype.toString`. The
kind-specific `toString`/`valueOf`/`toLocaleString` are deliberately left on the
thunk, because they resolve by the target's kind: a proxy of an array
stringifies `1,2`, not `[object Object]`.

Two divergences remain, both cases where node-js is more permissive than Node:

| case | node v26.7.0 | node-js |
| --- | --- | --- |
| `new Proxy(new Map([['a',1]]), {}).get('a')` | `TypeError: Method Map.prototype.get called on incompatible receiver #<Map>` | `1` — a builtin method read through a proxy binds to the TARGET, so the internal-slot check Node performs on `this` never runs |
| `structuredClone(new Proxy({a:1}, {}))` | `DOMException [DataCloneError]` | `{a:1}` — `structuredClone` has no uncloneable-value rejection at all (functions and `WeakMap` clone silently too), and node-js has no `DOMException` |

The spec's trap-result INVARIANT checks (10.5.x) are implemented in
`src/proxy.rs` with V8's wording: each trap's answer is compared with the
target's own descriptor through `ToPropertyDescriptor` /
`IsCompatiblePropertyDescriptor`, `ownKeys` goes through
`CreateListFromArrayLike(…, « String, Symbol »)`, `preventExtensions` /
`setPrototypeOf` / `isExtensible` must agree with the target, `construct` must
return an object, and `IsArray` refuses a revoked proxy
(`parity-scripts/objects/32_proxy_invariants.js`).

## The ES2025 set operations, the string exotic object, and the tag brand

Three whole-value views that node-js answered inconsistently. Each was found by
probing the reference rather than by reading code, and each is pinned by
`examples/setoperations.js` (byte-compared against node v26.8.1) plus the
`setops` and `strkeys` fuzz modes.

- **`Set` had none of the seven set operations.** `union`, `intersection`,
  `difference`, `symmetricDifference`, `isSubsetOf`, `isSupersetOf` and
  `isDisjointFrom` all reported `is not a function`. They are implemented as
  24.2.4 specifies, which means more than the obvious element math:
  - The right-hand operand is a **set-like record** (24.2.1.2 `GetSetRecord`):
    any object with a numeric `size` and callable `has`/`keys`, read in that
    order. `size` goes through `ToNumber` and is truncated toward zero, so
    `-0.5` is accepted while `-1.5` reports `RangeError: '-1' is an invalid
    size`; `NaN` reports `TypeError: The .size property is NaN`.
  - Each operation walks the **smaller** side. That is observable, not an
    optimization: it decides the result's order and whether the operand's `has`
    or its `keys` runs. `new Set([3,1,2]).intersection(new Set([2,3]))` yields
    the operand's order, `[2, 3]`, and never calls its `has`.
  - `union` and `symmetricDifference` take the operand's iterator **before**
    copying the receiver, so a `keys` that mutates the receiver is reflected in
    the result.
  - The result is always a plain `Set`: these methods are not species-aware, so
    `class S extends Set {}` produces a `Set`, matching node.
- **A string PRIMITIVE owned no properties.** `ToObject` boxes a string into an
  exotic whose own keys are its UTF-16 code-unit indices plus a non-enumerable
  `length` (10.4.3). node-js reported those for the explicitly boxed
  `new String('ab')` and an EMPTY result for `'ab'`, so `Object.keys`,
  `Object.values`, `Object.entries`, `Object.getOwnPropertyNames`,
  `Object.getOwnPropertyDescriptor(s)`, `Object.assign({}, 'ab')` and
  `for (const k in 'ab')` all disagreed with `'ab'[0]` and `'ab'.length`, which
  answered normally. Object spread (`{...'ab'}`) went through a different path
  and was already right, which is what kept the gap hidden. The string arm now
  lives in `own_enum_data_keys`, the one source of truth all of those read.
- **`Symbol.toStringTag` only reached the EXPLICIT brand call.**
  `Object.prototype.toString.call(o)` honored the tag; `String(o)`, `` `${o}` ``,
  `o + ''` and `o.toString()` — the spellings ordinary code uses — did not, and
  branded a tagged object `[object Object]`. The default `Object.prototype
  .toString` now performs the same 20.1.3.6 steps 16-17 lookup on every path.
- **A proxy whose `get` trap returns no callable `toString` refuses the
  conversion.** `String(new Proxy({}, { get: () => undefined }))` is a
  `TypeError` on node; node-js fell back to the `[object Tag]` brand and invented
  a conversion the trap had declined. The fallback is for exotics whose property
  funnel exposes no `toString` (`Map`, `Set`, `Promise`), so it is now skipped
  only when the proxy actually installs a `get` trap — a TRAPLESS proxy forwards
  to its target and still brands `String(new Proxy(new Map(), {}))` as
  `[object Map]`.

Known gaps found alongside them, unfixed:

| case | node v26.8.1 | node-js |
| --- | --- | --- |
| `'é'.localeCompare('é')` (precomposed vs decomposed) | `0` | `-1` — comparison is by code unit; there is no collation (Intl is absent) |

The first four rows of that table are CLOSED — see "What a builtin is" below.
`'é'.localeCompare` stays: it needs collation data this runtime has none of.

## What a builtin IS

A builtin was a callable dispatch thunk and nothing else: it answered a CALL and
had no properties, no identity and no brand. Everything in this section is one
consequence of that, each measured against node v26.8.1 and pinned in
`examples/builtinmeta.js`.

- **`name` and `length`.** `Math.max.name` and `[].slice.name` were `undefined`,
  and so was every `length`. `name` is now the function's own (the last segment
  of the key, or the table's when a legacy alias shares a function object:
  `String.prototype.trimLeft.name` is `trimStart`), and `length` comes from
  `src/arity.rs` — the ECMAScript intrinsics' arities, which are normative, read
  out of a reference engine by `cargo run --bin gen-arity` rather than typed by
  hand. A core-module function (`fs.readFileSync.length`) still reads
  `undefined`: those arities come from the signatures of node's own JavaScript
  and are specified nowhere.
- **The internal key leaked into output.** `console.log(Uint8Array.prototype.set)`
  printed `[Function: @proto:TypedArray:set]`, and `String(Math.max)` printed
  `[object Function]` because a builtin exposed no `toString` to invoke. Both now
  report node's forms — `[Function: set]` and
  `function max() { [native code] }` — and `typeof Math.max.bind` is `function`
  rather than `undefined`. `String(console.log)` is the ANONYMOUS native-code
  form, as it is in node, where the console methods are wrappers.
- **Namespace members owned no descriptor.**
  `Object.getOwnPropertyDescriptor(Math, 'PI')` was `undefined`, which reads as
  "no such property" to the shim/polyfill family that probes before patching.
  Members now answer with the attributes node reports: a constant (and a
  constructor's `prototype`) frozen, a function's own `name`/`length` read-only
  but configurable, an ordinary method writable, and a core module's exports
  enumerable as well. Globals answer too: `getOwnPropertyDescriptor(globalThis,
  'structuredClone')` was `undefined` for every lazy global binding.
- **Enumeration disagreed with what could be read.**
  `Object.getOwnPropertyNames(Math)` listed 35 methods and none of the eight
  constants that read back fine; `Number` listed neither its constants nor
  `length`/`name`/`prototype`; a builtin function reported no own names at all
  where node reports `[ 'length', 'name' ]`. The method tables for
  `Math`/`Number`/`Reflect` are now in V8's own order, so those three lists match
  node exactly.
- **A namespace was a function.** `typeof Set.prototype` was `"function"`,
  `Math instanceof Function` was `true`, `Math instanceof Object` was `false`,
  `Object.prototype.toString.call(Set.prototype)` was `[object Function]`, and
  `console.log(Math)` printed `[Function: Math]`. Callability is now a property
  of the builtin rather than of its representation: the namespace objects and the
  `<Ctor>.prototype` handles are data (`Function.prototype` excepted — that one
  really is callable), so `typeof`, `instanceof`, the brand and `util.inspect`
  all agree, and `JSON.stringify(Math)` is `{}` instead of `undefined`.
- **The brand check never ran.** `Set.prototype.union.call([], new Set())`
  reported `union is not a function` — that the method does not exist, rather
  than that the receiver is the wrong kind of object. `Set`, `WeakSet`, `Map`,
  `WeakMap`, `Promise`, `Date` and `%TypedArray%` now throw node's message, with
  the receiver rendered the way V8's side-effect-free stringifier renders it: a
  primitive by value, an object that still inherits `Object.prototype.toString`
  as `#<Ctor>`, anything with its own `toString` by its builtin brand. `Date` and
  `%TypedArray%` each split their methods in two, because V8 does: `getTime` and
  `fill` report `this is not a Date object.` / `this is not a typed array.`,
  while `toISOString` and `slice` take the branded form.

Still open in the same area:

| case | node v26.8.1 | node-js |
| --- | --- | --- |
| `console.log(require('util'))` | the module's members | `Object [util] {}` — rendering a member means allocating its value, and inspect runs under the host borrow |
| `console.log(Object.prototype)` | `[Object: null prototype] {}` | `{}` — the prototype object is ordinary here |
| `Object.getOwnPropertyDescriptor(globalThis, 'process')` | an ACCESSOR (node defines it lazily) | a data descriptor |
| `Object.getOwnPropertyDescriptor(Set.prototype, 'size')` | an accessor descriptor | `undefined` — a builtin prototype's accessors own no descriptor |
| `Object.create(Map.prototype).constructor` | `Map` | `Object`, and `instanceof Set` is false for `Object.create(Set.prototype)` — a builtin prototype carries no `constructor` link |

Two more borrows and one message, found in the same pass:

- **A wrapper prototype carried only its three conversion methods.**
  `String.prototype`, `Number.prototype` and `Boolean.prototype` are real
  objects here, and only `toString`/`valueOf`/`toLocaleString` were installed on
  them, on the reasoning that `s.charAt(0)` reaches the primitive through the
  method dispatcher anyway. That is true of a direct call and false of the
  generic-borrowing form libraries use: `String.prototype.trim` read `undefined`,
  so `String.prototype.trim.call(s)` and `Number.prototype.toFixed.call(n)` threw
  `Cannot read properties of undefined`. The prototypes now carry every method
  of their type, taken from the same list the dispatcher matches against, so the
  two views cannot drift. `Array`/`Object`/`Date`/`RegExp`/`Map`/`Set` already
  worked and are pinned alongside them in `examples/protoborrow.js`.
- **A method call on a nullish base reported the wrong failure.**
  `undefined.foo()` is a `[[Get]]` followed by a call (13.3.6), so the failure is
  the property read: node says `Cannot read properties of undefined (reading
  'foo')`. node-js ran the whole dispatch against the nullish receiver and
  reported `undefined.foo is not a function` — pointing at the callee rather than
  at the base that was nullish, for the most common runtime fault in JS. A base
  that EXISTS and lacks the method still reports the call (`({}).nope()` is
  `nope is not a function`), and optional chaining still short-circuits.

| still open | node v26.8.1 | node-js |
| --- | --- | --- |
| `(void 0)()` | `(void 0) is not a function` | `undefined is not a function` — the call-site text table records a callee's source text, and this callee is an expression rather than a name |


## Byte views

A typed array is a window onto an `ArrayBuffer` here, but three of its methods
did not treat it as one. Each was found by the `byteview` fuzz mode, which is
new: the fuzzer's grammar named `Uint8Array` twice in 2,700 lines and `DataView`
not at all, so none of this had ever been generated. Pinned in
`examples/byteviews.js`.

- **`fill` did not fill.** 23.2.3.9 writes THROUGH the view and answers the
  receiver; this built a fresh array instead, so `u.fill(9)` left `u` untouched,
  `u.fill(9) === u` was `false`, and a second view onto the same buffer saw
  nothing. The `start`/`end` arguments were dropped as well, so `fill(9, 1, 2)`
  overwrote the whole array rather than one element.
- **`toReversed` / `toSorted` / `with` were missing.** All three reported `is not
  a function`. They answer a new view of the receiver's own element kind
  (`TypedArrayCreateSameType`, so a `Buffer` receiver yields a `Uint8Array`), and
  `with` rejects an out-of-range index with `RangeError: Invalid typed array
  index`.
- **`Uint8Array.BYTES_PER_ELEMENT` was `undefined`** on the constructor — only
  the instance carried it, which breaks the `n * Ctor.BYTES_PER_ELEMENT` idiom.
- **A 64-bit view accepted only a BigInt.** `ToBigInt` (7.1.13) is not the
  identity test: `a[0] = true` stores `1n`, `'12'` stores `12n`, `[]` stores
  `0n`, and only a Number is refused — with the value named
  (`Cannot convert 1 to a BigInt`), not the constant text this reported for all
  seventeen inputs. `DataView.prototype.setBigInt64` took the same wrong path.
- **A negative `DataView` index was clamped to zero.** `dv.getUint8(-2)` quietly
  read the first byte where node throws `RangeError: Offset is outside the bounds
  of the DataView`. `ToIndex` still truncates a fraction toward zero, so
  `dv.getUint8(1.9)` reads index 1.

## Inspection, structural equality, and the assert diff

The renderer and the comparison behind `assert` were both blind to a value's
INTERNAL state — the part of a Date, a byte view or a collection that is not an
enumerable property — and each was wrong in a way the other hid. Pinned in
`examples/inspectoptions.js`, `examples/assertdiff.js`, `examples/deepequal.js`
and `examples/dates.js`.

- **`deepStrictEqual` passed for values that differ.** Every heap value that was
  not an Array or a plain Object took the object path, whose property list came
  back EMPTY for it; two empty property lists compare equal, so
  `assert.deepStrictEqual('abc', 'abd')` passed, as did any two Dates, RegExps,
  byte views, Buffers, Errors, Symbols, BigInts, boxed primitives, functions,
  Sets and Maps — and anything containing one. An assertion that cannot fail is
  worse than no assertion. Values that are leaves are now compared as leaves,
  Maps and Sets structurally and order-insensitively, RegExps by source and
  flags, and an object's brand slots alongside its properties.
- **A Date rendered as `{}`.** Its time value lives in an internal slot, so
  `console.log(new Date())` — and a Date inside any array, object, Map or Set —
  printed an empty object.
- **A Map or Set never wrapped.** Both joined their members onto one line
  regardless of `breakLength` or `compact`, where node lays them out with the
  same routine as a plain object.
- **`util.format('%s')` was `String()` for everything.** Node inspects an object
  unless the SCRIPT gave it a `toString`, so `%s` on a Map, Set, Date or boxed
  primitive printed `[object Object]`. Buffers and typed arrays are the
  exception node stringifies. `%s` on a number also goes through node's number
  formatter, which is what distinguishes `-0` from `0`.
- **`%o` was an alias of `%O`.** It implies `showHidden` and depth 4.
- **`inspect` ignored `sorted`, `maxArrayLength`, `customInspect` and
  `showHidden`,** and `compact: false` left the array column grid on while
  `compact: N` capped it at a hardcoded twelve columns instead of `N * 4`.
- **`AssertionError` carried no diff.** Node renders both operands and prints a
  line diff of the renderings; only two single-line operands take the
  `actual !== expected` form. Ported from `lib/internal/assert/myers_diff.js`.
- **`[util.inspect.custom]` was never called, and `util.inspect.custom` was
  `undefined`.** The inspect walk runs under a host borrow and cannot call JS,
  so the custom methods in the subtree it will expand now run in a pre-pass
  with node's `(depth, options, inspect)` arguments, and the walk substitutes
  each answer (`parity-scripts/stdlib/39_inspect_custom.js`).
- **`inspect` ignored `numericSeparator`, `maxStringLength`, `getters` and
  `showProxy`,** and printed a RegExp's own properties as nothing. Getter values
  are read in the same pre-pass as custom inspect methods
  (`parity-scripts/stdlib/40_inspect_options.js`). A getter that throws prints
  this runtime's `stack`, whose frames differ from node's.
- **`util.format` swallowed throws.** `%j` on a BigInt and `%d`/`%i`/`%f` on a
  value whose coercion reaches a Symbol are TypeErrors in node; each printed
  `undefined` or `NaN`. `parseInt`/`parseFloat` had the same root cause — they
  read the argument's brand instead of running `ToString`, so a scripted
  `toString` was ignored too.

Still divergent, and why:

- **An `fs.promises` settlement is a microtask.** The CALLBACK forms are fixed
  (see "FIXED in round 18" below): an `fs`, `zlib`, `crypto` thread-pool or
  `child_process.exec` callback waits in an I/O-completion queue that the loop
  services after the microtask checkpoint. The promise forms still settle when
  the call returns, so `await fs.promises.readFile(p)` resumes in the same
  microtask round as jobs queued after the call, where node resumes it from the
  poll phase.
- **Compound and logical assignment evaluate a computed key TWICE.**
  `o[k()] += 1` calls `k` twice where node calls it once; the parser desugars
  `a op= b` to `a = a op b`, which duplicates the target expression. Simple
  assignment is fixed (the target reference is evaluated before the right-hand
  side, 13.15.2, pinned in `examples/assignorder.js`); the compound forms need
  the operator carried on the AST node so the reference can be evaluated once.
- **`Symbol.prototype` is missing `[Symbol.toPrimitive]`, its branded
  `description` getter, and its `Symbol.toStringTag`.** The brand check on its
  methods is in place — `String(Symbol.prototype)` used to recurse until the
  stack overflowed and ABORTED the process, and now throws a catchable
  TypeError — but node reaches that TypeError through `@@toPrimitive` and so
  words it differently, `Symbol.prototype.description` answers `undefined`
  rather than throwing, and
  `Object.getOwnPropertyDescriptor(Symbol,'prototype').value` renders `{}` where
  node renders `Object [Symbol] {}`. Every other builtin namespace already
  carries its tag.
- **`String(Map.prototype)` throws** where node answers `[object Map]`.
- **A Buffer under `showHidden` cannot match.** Node's output exposes its 8 KB
  pool allocator — `[byteOffset]: 144`, a `[buffer]` of `[byteLength]: 65599`,
  and `parent`/`offset` getters — none of which exist here, where a Buffer owns
  its bytes. The values are allocator state, not observable semantics.
- **`Object.getOwnPropertyNames(X.prototype)` is right for the intrinsics whose
  prototype is a builtin namespace, and still wrong for the six whose prototype
  is a real object.** `Map`, `Set`, `Promise`, `Date`, `Array`, `RegExp`,
  `ArrayBuffer`, `DataView`, `WeakMap`/`WeakSet`/`WeakRef`,
  `FinalizationRegistry`, `URL`, `URLSearchParams`, `TextEncoder`/`TextDecoder`
  answer from the generated `arity::PROTO_MEMBERS` table and match node
  (`examples/protomembers.js`). `String`, `Number`, `Boolean`, `Symbol`,
  `Error` and the typed arrays have a wrapper object as their prototype, so the
  answer comes from that object's property map and lists the methods this
  frontend implements rather than node's set.
- **Reading an accessor member off a prototype answers `undefined` instead of
  throwing.** `Map.prototype.size` and `URL.prototype.href` are brand-checked
  getters in node, which throws `TypeError: Method get Map.prototype.size
  called on incompatible receiver`; here the name resolves to no thunk and the
  read yields `undefined`. `Object.values(URL.prototype)` throws in node for
  the same reason and returns an array here.
- **A method read off a NON-intrinsic instance is still bound to it.** Reading
  an ECMAScript intrinsic off an instance now gives the one shared function
  node gives (`[1].push === Array.prototype.push`, pinned in
  `examples/methodidentity.js`), but a method of a node-implemented class —
  `EventEmitter`, `Buffer`, a stream, a `Timeout` — is still a thunk bound to
  the receiver it was read off. So `const on = emitter.on; on('x', f)` works
  here and throws in node, and `emitter.on !== EventEmitter.prototype.on`.
- **Two destructuring errors report a V8-internal rendering of their source.**
  A nullish source now names the pattern's first property and the source
  expression the way node does (`examples/destructurefail.js`), but two forms
  are reached through a name the user never wrote. In PARAMETER position node
  says `Cannot destructure property 'w' of 'object null' as it is null`; here
  the source is a compiler-generated parameter slot, so the guard is skipped
  and the ordinary property-read error stands. A nested ARRAY pattern under an
  object key (`const { a: [b] } = { a: null }`) reports
  `Cannot destructure property 'Symbol(Symbol.iterator)' of
  '{(intermediate value)}'`; here it reports that the value is not iterable.
  Neither rendering is reproducible without inventing text for an expression
  that has none.
- **A function PARAMETER has no temporal dead zone.** Block, function-body,
  `for`-head, `switch` and module-top-level dead zones are in place
  (`examples/deadzone.js`), but parameters are initialized into one scope with
  no per-parameter hoist, so `function f(a = b, b = 2) {}` reads `b` as
  `undefined` where node throws `Cannot access 'b' before initialization`.
- **The `with` statement does not parse.** A sloppy-mode-only form, and the
  one statement that makes a scope lookup dynamic, so nothing in this frontend
  is shaped for it — `eval("with({a:1}){ a }")` is a SyntaxError here.
- **Parser SyntaxError messages follow V8's token vocabulary.** A token the
  grammar has no place for is reported as `Unexpected token ')'`, `Unexpected
  identifier 'x'`, `Unexpected number`, `Unexpected string`, `Unexpected end of
  input` and so on; the early errors node raises (labels, jumps, assignment
  targets, `const` without an initialiser, duplicate parameters under a strict
  body, `??` mixed with `||`, a regex literal's pattern, strict-only forms)
  carry its wording as well (`parity-scripts/lang/38_syntax_error_wording.js`).
  Still different: a stray `await`/`yield` operand outside its function kind is
  worded by V8 only in the cases handled, an invalid escape in an UNTAGGED
  template literal is not an early error, `new.target` at the top level of a
  `-e`/stdin script is accepted (node rejects it there; the CommonJS wrapper
  makes it legal in a file), and the cover-grammar position of `({ a: 1 }) = 1`
  is recognised only when the whole target is parenthesised.
- **`for-of` does not close its iterator when the body THROWS.** `break`,
  `return` and a labeled break all call `return()` (pinned in
  `examples/iterclose.js`), and so does an abrupt callback in the consumers
  that step an iterator themselves. A throw propagating out of the loop body
  does not: the iterator is parked on the VM stack and the unwind walks past
  it. Closing it needs the loop body wrapped in an implicit `finally`, which
  changes the bytecode shape of every `for-of`.
- **The comparator CALL COUNT differs from V8's**, and so does the argument
  order within a comparison. `[5,4,3,2,1].sort(cmp)` calls `cmp` 5 times here
  and 8 times on node; `toSorted` on the same input is 5 here and 4 there —
  node's own two methods disagree with each other. The number of comparisons a
  sort performs is not specified, so this is a divergence rather than a defect,
  but it means no record may assert a comparison count or an
  observed argument pair. `examples/sortmutation.js` guards every mutation to
  fire exactly once for that reason.
- **An ARRAY-literal callee renders as its VALUE, not its source.** `[1,2]()`
  reports `1,2 is not a function` where node says `[1,2] is not a function`;
  node prints the literal as written. Only the EMPTY array has a fixed
  spelling, which `callee_text` already has — printing a general one means
  reconstructing source text from the AST, the same gap as
  `Function.prototype.toString` above. A non-empty OBJECT literal does not have
  this problem: V8 renders it `{(intermediate value)}`, which is a fixed
  spelling (`examples/iterableerrors.js`).
- **A spread whose literal holds two DIFFERENT sources renders the value.**
  `[...a, ...b]` compiles to one `BUILD_ARGS` op, so the compile-time text
  table cannot say which of the two failed; naming the wrong one is worse, so
  the value rendering stands there. One spread, or several with the same
  source text, are named.
- **A node-specific symbol member is absent from every listing.**
  `Object.getOwnPropertySymbols(URL.prototype)` omits
  `Symbol(nodejs.util.inspect.custom)`, which node puts on the four WebIDL
  prototypes and on `Buffer.prototype`. `gen-arity` emits only WELL-KNOWN
  symbols, since those are the ones with an `@@name` spelling this frontend can
  round-trip; a registered symbol would need its full description carried
  through the table. The ECMAScript prototypes' listings all match
  (`examples/protolistings.js`).
- **`Buffer.prototype`'s member list is node's own JavaScript.** It reports 63
  names here against node's 96, in a different order, and omits the
  `*Slice`/`*Write` internals and the `readUint*`/`writeUint*` aliases. The
  core-module surface is deliberately outside `gen-arity` (README says so):
  those names are properties of node's implementation, not of any
  specification, so transcribing them would pin this frontend to one node
  build.
- **Node's timer and tick globals have no `length` or `prototype`.** The same
  scope line leaves `setTimeout`, `setInterval`, `setImmediate`,
  `clearTimeout`/`clearInterval`/`clearImmediate`, `process.nextTick` and
  `fetch` out of `gen-arity`, so `setTimeout.length` is `undefined` (node: `2`)
  and `Object.getOwnPropertyNames(setTimeout)` is `['name']` (node:
  `['length', 'name', 'prototype']`). The `builtinmeta` fuzz mode reports these
  on every run; widening the generator's global list is the open decision.
- **`Temporal` is absent**, so `Date.prototype` lists 47 own keys where node
  lists 48 (`toTemporalInstant`) — the remaining `examples/protolistings.js`
  and `examples/protomembers.js` divergence under `parity`.
- **`gen-arity` must run against the same node the corpus does.** `src/arity.rs`
  now carries four tables, all transcribed from the reference binary:
  `BUILTIN_ARITY`, `PROTO_MEMBERS`, `PROTO_ACCESSORS`, `PROTO_READONLY`.
  Regenerating against a different node version rewrites all four at once, so
  the diff is large and every row of it is a claim about that engine. Check the
  version before blessing one in.
- **A sloppy `arguments` object is not MAPPED to its parameters.** 10.4.4 makes
  `arguments[i]` and the i-th parameter one storage location when the function
  is sloppy and its parameter list is simple: `function f(a) { a = 99; return
  arguments[0] }` is 99 in node and 1 here, and the reverse assignment is the
  same. `Object.defineProperty(arguments, '0', {value: 42})` likewise does not
  reach `a`. Everything that makes the object UNmapped — a default, a rest, a
  destructured parameter, `'use strict'` — already agrees, because this is
  always the unmapped form.

  The blocker is not the `arguments` object: it is that the compiler resolves a
  parameter to a VM SLOT (`Op::SetSlot`, `slot_of`), so the call environment's
  `vars` map is a stale copy and an env-backed alias sees nothing. Measured
  while attempting it — the map was built correctly and `read_name` still
  reported the pre-assignment value. A faithful mapping has to alias the slot,
  which outlives nothing: the arguments object can escape the call. That is the
  same representation problem as the note above about it being a real Array.
  `examples/argumentsobject.js` pins everything else and deliberately omits the
  three lines that would show the mapping.
- **`toLocaleString` ignores its `locales` argument**: every locale formats as
  en-US. The `options` bag is honored (see "the locale surface" above).
- **Children and `zlib` jobs are run SYNCHRONOUSLY, so two outstanding
  callbacks interleave in call order.** Node runs a child on the event loop and
  a `zlib` job on the threadpool, so `zlib.gunzip(bad, cb1); cp.exec(cmd, cb2)`
  fires `cb1` first — the decode finishes while the fork is still in flight.
  Here each call runs to completion and queues its callback, so `cb2` fires
  second only because it was called second; `cp.execFile('missing', cb)` is the
  sharpest case, since node reports the `ENOENT` before any already-started
  child has exited. Each callback's own arguments agree exactly
  (`examples/callbackerrors.js`, which chains its steps so the order is the
  call order on both). Fixing it means real async children, which the
  `child_process` module header already records as its limitation.
- **`crypto.getHashes()` and `getCiphers()` list what is implemented, not
  OpenSSL's tables.** The digests are MD5, SHA-1, SHA-2, SHA-3, SHAKE, RIPEMD-160
  and BLAKE2 under each of their OpenSSL names; the ciphers are AES in CBC, CTR,
  ECB and GCM, and ChaCha20-Poly1305. `createHash('sm3')`, cSHAKE, and the CCM,
  OCB, XTS, CFB and key-wrap modes are refused as unknown.
- **`perf_hooks.performance` is a builtin NAMESPACE, not a `Performance`
  instance.** Its methods all answer correctly and `timeOrigin` is a number, but
  `performance.constructor.name` reads `Object` where node reads `Performance`,
  because the value is a `JsObj::Builtin` rather than a tagged instance object
  with a prototype. Every other native class now links to its class prototype at
  construction (`examples/cryptostate.js` pins the `Hash` case); this one has no
  instance object to link.
- **`Object.keys` of a native instance is missing node's INTERNAL own
  properties.** Node's own classes carry implementation state as own
  properties — `_events` and `_writableState` on a `Sign`, `_handle` on a
  `net.Socket` — and `Object.keys` and `JSON.stringify`
  report them. This runtime has no equivalent state and does not invent any, so
  those lists are empty where node's are not. The PUBLIC surface agrees:
  everything node keeps on the prototype is on the prototype here too
  (`examples/nativeshapes.js`), and no public field leaks into an enumeration.
- **A `StringDecoder`'s internal `Symbol(kNativeDecoder)` own property is
  absent.** Node keeps the partial-sequence buffer there and `util.inspect`
  prints it; this runtime tracks the same state elsewhere and does not invent a
  slot to match. `encoding` — the one public own property — agrees.
- **`crypto` key objects carry no `asymmetricKeyDetails`.** The accessor exists
  on `AsymmetricKeyObject.prototype` and answers `undefined`; node reports the
  modulus length, public exponent, curve name and the rest, which needs the key
  material parsed rather than held as PEM text.

## FIXED in round 15 — the lexer, the early-error pass and builtin argument checks, verified against node v26.11.1

Found by reading what the existing corpus did not exercise, then by the new
fuzz modes (`numlit`, `syntaxerr`, `regexsyntax`, `regexprotocol`, `reflect`,
`datefield`, `bigintwrap`, `typedcoerce`). Each row is pinned in
`tests/language_parity.rs` (CI, no `node`) and in a `parity-scripts/` file
(live reference).

| Case | node | was |
|---|---|---|
| `5..toString()`, `1.e3`, `1.5.5` | `"5"`, `1000`, `SyntaxError` after `1.5` | `SyntaxError: bad number` for every literal with a second `.` |
| `1_`, `1__0`, `0_1`, `3in []`, `0b12`, `07e1` | the distinct V8 errors | accepted (`1_` was `1`) |
| `` `'${s.replace(/'/g, `'\\''`)}'` `` | the string | `SyntaxError: Unexpected end of input` — the field was cut at a quote inside a regex literal |
| `var ab = 3; ab` | `3` | `unexpected character '\\'` |
| `"\101"`, `"\1\12"`; a malformed `\x`/`\u` | `A`; `SyntaxError` | the digits left in place; accepted |
| `<!-- c`, `--> c` at a line start | comments | `SyntaxError` |
| `throw\n1`, `do ; while (0) 1`, `yield\n* 2` | `SyntaxError`, `1`, `SyntaxError` | `1` thrown, `SyntaxError`, a delegation |
| `a: a: 1`, `class { constructor(){} constructor(){} }`, `({ __proto__: 1, __proto__: 2 })`, `({ get a(x) {} })`, `class A { #a; #a }` | `SyntaxError` | all accepted |
| `let x; let x` inside `eval` | `SyntaxError` | accepted (the check ran for a script, not for `eval`) |
| `for (let i of []) { var i }`, `for (const x = 1 of [])`, `for (let i, j of [])` | `SyntaxError` | accepted / worded differently |
| `1 = 2`, `x?.y = 1`, `f() = 1` | `SyntaxError`; `SyntaxError`; the call runs, then `ReferenceError` | `invalid assignment target`; evaluated (`x` is not defined); `SyntaxError` for the whole script even in dead code |
| `({ a = 1 })`, `({ a: 1 }) = 1`, `[a, ...b, c] = []` | `SyntaxError` | accepted |
| `function f(a, a) { 'use strict' }`, `function f(a = 1) { 'use strict' }`, `(a, a) => 1` | `SyntaxError` | accepted |
| `a ?? b \|\| c`, `export default 1`, `import x from 'y'`, `const x`, `let let = 1`, `class { }`, `return 1` in `eval` | `SyntaxError` with V8's wording | accepted or a different message |
| a regex LITERAL with a bad pattern or flags inside code that never runs | `SyntaxError` before the program starts | a runtime error, only if reached |
| `globalThis.parseInt("5")`, `globalThis["Number"]("7")` | `5`, `7` | `TypeError: … is not a function` for every builtin global called through the global object |
| `Map()`, `Set()`, `WeakMap()`, `Promise()` | `TypeError: Constructor Map requires 'new'` | constructed a collection |
| `Uint8Array(1)`, `DataView(buf)`, `URL('x')` | the `requires 'new'` / `Class constructor … cannot be invoked` wordings | `Uint8Array is not a function` |
| `new AggregateError()`, `new AggregateError(1)` | `TypeError: … is not iterable` | an empty `errors` |
| `new Int8Array([Infinity])`, `new Uint8Array([Infinity])`, `new Int32Array([1e20])` | `0`, `0`, `1661992960` | `-1`, `255`, `-1` (the conversion saturated through `i64`) |
| `new Uint8ClampedArray([2.5, 0.5])` | `2,0` (ties to even) | `3,1` |
| `new Uint8Array([1n])`, `new Int8Array({ length: 2 })` | `TypeError`, length 2 | `[1]`, length 0 |
| `new Float32Array([3, NaN, -0, 0]).sort()` | `-0,0,3,NaN` | an unordered result (NaN compared equal to everything) |
| `delete u8[0]`, `Object.defineProperty(u8, 0, { writable: false })`, `Reflect.defineProperty(u8, 9, {})` | `false`, `TypeError`, `false` | `true`, accepted, `true` |
| `Reflect.isExtensible(1)`, `Reflect.getOwnPropertyDescriptor(1, 'a')`, `Reflect.setPrototypeOf({}, 1)`, `Reflect.defineProperty({}, 'k', 1)` | `TypeError` | `true`, `undefined`, `true`, `true` |
| `Reflect.apply(1)`, `Reflect.construct(function () {}, [], 1)` | the callable / constructor wording | `CreateListFromArrayLike called on non-object`, `{}` |
| `Object.defineProperty({}, 'k', { get() {}, value: 1 })`, `{ get: 1 }` | `TypeError` | defined; a throwing descriptor getter was swallowed |
| `Object.defineProperty({}, 'k', {})` | a property holding `undefined` | no property |
| `BigInt.asUintN(2**53, 1n)`, `asIntN(8, 1)`, `asUintN(2**40, 1n)` | `RangeError`, `TypeError`, `1n` | `0n`, a different message, `0n` (the width was truncated to 32 bits) |
| `BigInt([7])`, `BigInt(Object(3n))` | `7n`, `3n` | `TypeError` (no ToPrimitive) |
| `new Date(0).setUTCMinutes()`, `Date.UTC(275760, 8, 13, 0, 0, 0, 1)`, `new Date(-0.5).getTime()` | `NaN`, `NaN`, `0` | a number, `8640000000000001`, `-0` |
| `new Date(-62198755200000).toUTCString()`, `Date()` | `… -0001 …`, a string | `-001`, `TypeError: Date is not a function` |
| `(0.5).toFixed()` | `1` | `RangeError` (a missing argument was NaN) |
| `/\w/.test('é')`, `/\s/.test('\x85')`, `/\./.test(' ')`, `/^b/m.test('a\rb')` | `false`, `false`, `false`, `true` | `true`, `true`, `true`, `false` |
| `/[\d-x]/`, `/\u{61}/` without `u`, `/\x4/`, `/\p{Foo}/` without `u`, `/(?=a)+/` | valid (Annex B) | a regex-layer error |
| `/(/`, `/a{2,1}/`, `/\-/u`, `/{/u`, `/(?<a>.)(?<a>.)/` | V8's reasons | the regex layer's own text, or accepted |
| `'aaba'.replace(/a/y, 'X')`, `'aaba'.match(/a/gy)`, `[...'aaaaa'.matchAll(r)]` with `r.lastIndex = 3` | `Xaba`, `['a','a']`, two matches | `XXbX`, three matches, five |
| `'abc'.replace(/b/, '$<x>')` | `a$<x>c` | `ac` |
| `setTimeout.length`, `process.nextTick.length`, `timers.setImmediate.length` | `2`, `1`, `1` | `undefined` |

### Still open — found in round 15, not fixed

Each needs substrate this frontend does not have; none is approximated.

- **`Math.pow`/`**` use the platform `pow`.** V8 calls `std::pow` of its own
  build; the other transcendental functions are a port of `ieee754.cc`
  (`src/ieee754.rs`), written with the fused multiply-adds clang emits for
  AArch64, so results match node on arm64 and may differ in the last digit from
  a node built for a target without FMA contraction.
- **Mapped `arguments` is an Array with an alias table**, not an exotic object:
  `Object.defineProperty` on an `arguments` index does not unmap it, and
  `Object.freeze(arguments)` leaves the alias live.
- **`(0, eval)(src)` sees the module's top-level bindings**, because the entry
  source is compiled as global code rather than as the CommonJS wrapper function
  (see the entry-point table above).
- **`Intl`, `Atomics` and `SharedArrayBuffer` are absent.** `Event`, `EventTarget`
  and `CustomEvent` are implemented (`src/stdlib/event_target.rs`, a port of
  node's `lib/internal/event_target.js` for a target with no DOM tree):
  registration-order dispatch, `once`/`capture`/`signal` options, duplicate
  suppression, `handleEvent` objects, `stopImmediatePropagation`,
  `preventDefault`/`cancelable`/`returnValue`/`cancelBubble`, `initEvent`,
  `composedPath`, the `ERR_EVENT_RECURSION`/`ERR_INVALID_ARG_TYPE`/
  `ERR_MISSING_ARGS`/`ERR_INVALID_THIS` rejections, and a throwing listener
  re-raised on the next tick as an `uncaughtException`. `AbortSignal` inherits
  from `EventTarget` (its `abort` listeners and `onabort` receive the `Event`;
  `onabort` keeps the listener position of its first assignment, as node's
  `defineEventHandler` does), and `events.addAbortListener` / `util.aborted` go
  through that same listener list. What differs: `Event.prototype`'s members
  enumerate with the methods grouped around the accessors rather than in node's
  interleaved order (`composedPath` and `stopPropagation` come last), the
  constructors carry no `length`/`NONE…` own keys
  (`Object.getOwnPropertyNames(Event)`), `Object.getPrototypeOf(CustomEvent)` is
  not `Event`, and the `AddEventListenerArgumentTypeWarning` for a nullish
  listener is written synchronously where node defers it to the next tick.
- **A non-`u` regexp steps by code point, not code unit** (the engine's
  semantics). A capture inside a quantified group is corrected after the match
  (`regexp::CaptureMap`): it is dropped unless it lies inside the span of the
  group's last iteration, and an empty capture under a `min == 0` quantifier is
  dropped. Not seen by that correction: an empty capture left at the start of
  the last iteration, and a backreference read inside the loop. A lazy
  quantifier whose iteration may be empty (`/(a*?)*/`) also matches differently.
- **`RegExp.prototype[Symbol.match|matchAll|replace|search|split]` are absent as
  properties** (the instance forms work). They are not in the generated
  `src/arity.rs` table, whose well-known-symbol set is fixed in `gen-arity`.
- **`v`-mode class set operations are not validated** (`[a-z&&[^aeiou]]`,
  `[a&&&b]`), and `\q{…}` is rejected by the engine.
- **`%TypedArray%` is not an intrinsic** (`Object.getPrototypeOf(Int8Array)` is
  `Function.prototype`), a view over a resizable `ArrayBuffer` does not track
  its length, and a typed array does not keep expando string-keyed properties.
- **A function's own `length` and `name` are synthesized and fixed.**
  `Reflect.deleteProperty(fn, 'length')` does not remove the property, a
  `defineProperty` that makes one writable is not honoured by a later
  assignment.
- **Annex B function-in-`if` hoisting is absent**: `if (1) function f() {};
  typeof f` leaves `f` undefined outside the statement.
- **`new Function('a', '/*', '*/){')`** is accepted; node rejects a parameter
  list that does not parse on its own.

### Still open — found by the round-2 modes, not fixed

- **A lone surrogate cannot be represented** (`'\ud800'` reads as U+FFFD), so
  `isWellFormed`, `encodeURIComponent`, `JSON.stringify` of one and
  `normalize` disagree; the new Unicode and JSON modes do not generate them.
- **Array destructuring closes the iterator BEFORE binding the elements**, so
  when binding itself throws (`const [[x]] = it`) the throw is reported after
  `return()` has run, and a throwing `return()` wins over the binding error.
  The defaults and nested patterns also run after every `next()` rather than
  interleaved with them.
- **Spreading or destructuring an iterator that has no `next`** is
  `undefined is not a function`; V8 words array spread and call spread
  differently (`it is not iterable`, `Math.max is not a function`).
- **`Array.prototype.join`/`Object.fromEntries` over a Proxy of an array**
  consult `has` and read every index eagerly; node reads `Get` only, lazily.
- **`Object.defineProperty(map, Symbol.toStringTag, …)`** does not change
  `Object.prototype.toString.call(map)`.
- **`Object.assign('abc', {0: 'z'})`** words its refusal for the primitive,
  not the String wrapper.
- **`Object.getOwnPropertyDescriptor(Array, 'prototype').value`** inspects as
  `Object [Array] {}` where node prints `Object(0) []`.

## FIXED in round 16 — builtin subclasses and `super`, verified against node v26.11.1

Each row is pinned in `tests/language_parity.rs`.

| Case | node | was |
|---|---|---|
| `({ m() { return super.toString } }).m()`, `class A { m() { return super.toString } }` | `Object.prototype.toString` | `undefined` — the host's chain walk reads only the property maps it owns, and the builtin prototype methods are native |
| `class B { static m() { return super.call } }` | `Function.prototype.call` | `undefined` |
| `class C extends Map { get(k) { return super.get(k) } }`, likewise `Array`/`Set`/`Promise` | the inherited method runs | `TypeError: Cannot read properties of undefined (reading 'call')` |
| `Map.prototype.get.call(c, k)` with `c` a subclass instance that overrides `get` | the native `get` | the override, recursing until `RangeError: Maximum call stack size exceeded` |
| `class S extends Set { add(v) {…} }; new S().add === S.prototype.add`, likewise `Map`/`Array`/`Promise` | `true` | `false` — the kind's native method names were answered before the subclass prototype was consulted, so the READ and the CALL disagreed |
| `class D extends Map { set(k, v) { return super.set(k, v * 2) } }; new D([[1, 2]])` | `1 => 4` — the constructor adds each entry through `this.set` (`this.add` for a Set) | `1 => 2`: the native loop never called the override |
| `class B extends Map {}; B.prototype.set = 5; new B([[1, 2]])` | `TypeError: '5' returned for property 'set' of object '#<B>' is not a function` | constructed |

### Still open — found after round 16, not fixed

Measured at node-js 0.1.14 against node v26.11.1.

| Case | node | node-js |
|---|---|---|
| an uncaught throw from a file, `throw new TypeError("x")`, `throw 5` | node's fatal-exception report | FIXED in round 23 — see "Uncaught exceptions and stack frames" |
| `node --lsp`, `didOpen` of `let a = 1;\nlet b = 2;\nlet c = ;\n` | — (the diagnostic belongs on line 3) | FIXED in round 23: the parser records the token it stopped at (`parser::take_error_pos`), and the diagnostic sits on it (LSP line 2, character 8) |

## FIXED in round 17 — byte views, verified against node v26.12.0

Each row is pinned in `examples/viewbytes.js` or `examples/fdread.js`.

| Case | node | was |
|---|---|---|
| `hash.update(u16)`, `createHmac(alg, u16)`, `zlib.gzipSync(u16)`, `fs.writeFileSync(p, u16)`, `TextDecoder.decode(u16)` with `u16 = new Uint16Array([0x4241])` | the bytes `41 42` | the one byte `41`: `buffer::view_bytes` read a typed array's ELEMENTS truncated to a byte |
| `new TextDecoder().decode(arrayBuffer)`, `.decode(dataView)` | the bytes | `""` |
| `td.decode('abc')`, `.decode(null)` | `ERR_INVALID_ARG_TYPE` | `""` |
| `td.decode(new Uint8Array([0xe2, 0x82]), {stream: true})` then `td.decode(new Uint8Array([0xac]))` | `""` then `"€"` | two U+FFFD — `stream` was ignored; the BOM is now stripped only at the start of a stream |
| `new TextEncoder().encodeInto(src, dest)` | `{read, written}`, whole characters only | `encodeInto is not a function` |
| `new TextEncoder().encode()`, `.encode(undefined)` | an empty array | the 9 bytes of `"undefined"` |
| `new Blob([u16, arrayBuffer, dataView, 5, null, undefined])` | each part's viewed bytes; `null`/`undefined` stringified | elements truncated, an `ArrayBuffer` as `[object ArrayBuffer]`, `null` empty |
| `buffer.isAscii('a')`, `isUtf8(5)`, `isAscii(dataView)` | `ERR_INVALID_ARG_TYPE` | answered `true` |
| `buffer.isLatin1(str)` | whether every code unit is below `0x100` (it takes a STRING) | absent |
| `buffer.kMaxLength`, `kStringMaxLength`, `constants`, `INSPECT_MAX_BYTES` | `2**53-1`, `536870888`, `{MAX_LENGTH, MAX_STRING_LENGTH}`, `50` | `undefined` |
| `btoa('€')` | `InvalidCharacterError: Invalid character` | `"rA=="` (the low byte) |
| `btoa()`, `atob()` / `btoa({toString})` | `ERR_MISSING_ARGS` / the `toString` result | encoded `"undefined"` / `"[object Object]"` |
| `atob('a')`, `atob('ab=')`, `atob('a!b=')`, `atob('abcd=')` | WHATWG forgiving-base64: "not correctly encoded" / "Invalid character" | decoded leniently |
| `Buffer.from('12zz34', 'hex')` | `<Buffer 12>` — decoding stops at the first non-hex pair | `<Buffer 12 34>` (skipped the bad digits) |
| `buf.compare(target, tStart, tEnd, sStart, sEnd)` | compares the two ranges, each bound `validateOffset`ed | ignored every bound |
| `Buffer.compare('x', b)`, `buf.compare('x')` | `ERR_INVALID_ARG_TYPE` naming `buf1`/`target` | compared against nothing |
| `buf.set([1, 2])`, `buf.set(new Uint8Array([3]), 2)`, `buf.set(u16)` | element-wise copy, `ToUint8` per element | wrote nothing unless the source was a Buffer |
| `buf.equals(u16)`, `buf.indexOf(u16)`, `buf.indexOf([97])`, `buf.indexOf(null)` | `ERR_INVALID_ARG_TYPE` | `false` / searched |
| `Buffer.from('abab').indexOf(353)` | `0` (the needle is `353 >>> 0 & 0xff`) | `-1` (Rust's saturating `as u8` made it 255) |
| `Buffer.copyBytesFrom(view[, offset[, length]])` | a copy of the elements' bytes | absent |
| `crypto.randomFillSync(new Uint32Array(4), 1, 2)`, `(arrayBuffer)`, `(dataView)` | fills elements 1..3 (offset/size scaled by `BYTES_PER_ELEMENT`) | `Error: The "buf" argument must be a Buffer` |
| `randomFillSync(buf, 5)` / `(buf, 1, 4)` on a 4-element view | `ERR_OUT_OF_RANGE` for `offset` / `size + offset` | clamped silently |
| `crypto.randomFill(view, cb)` | `cb(null, view)` | the callback was read as the offset, and argument errors went to `cb` as a bare string instead of throwing |
| `fs.readSync(fd, u16, 1, 4, 0)`, into a `DataView` | the bytes land `offset` BYTES into the view | read 0 bytes |
| `fs.readSync(fd, buf, {offset, length, position})` | the options are honoured (`length` through `| 0`) | ignored — the object was read as an offset |
| `fs.readSync(fd, buf, 0, 2, 4)` then a position-less read | the second read starts where the descriptor was: a positioned read is `pread` | the descriptor had been `seek`ed |
| `readSync` with a bad `buffer`/`offset`/`length`/`position` or an empty buffer | node's `ERR_INVALID_ARG_TYPE` / `ERR_OUT_OF_RANGE` / `ERR_INVALID_ARG_VALUE` | clamped or read 0 |
| `fs.readvSync(fd, [buf, new Uint8Array(3)])` | fills both views | skipped every non-Buffer view |
| `fs.read(fd, buf, 0, 2, 0)` with no callback, `fs.read(fd, arrayBuffer, …, cb)` | throws `ERR_INVALID_ARG_TYPE` synchronously | returned `undefined` / handed `cb` the error |
| `fs.read(fd, {buffer, position}, cb)`, `fs.read(fd, buf, {position}, cb)` | the params / options forms | positional only |
| `new StringDecoder().write(u16)`, `.write(dataView)` | the viewed bytes | elements truncated / `""` |
| `decoder.write([65])`, `.write(5)`, `.write()` | `ERR_INVALID_ARG_TYPE` | decoded |
| `decoder.end('xy')` after a held-back byte | `'xy'` then the flushed `U+FFFD` — a string chunk passes through untouched | the string's bytes were decoded after the held byte |

Also in round 17, pinned in `examples/querystring.js` and `examples/webglobals.js`:

| Case | node | was |
|---|---|---|
| `querystring.parse` with `null`/`0`/`false` separators, `maxKeys` counting pairs (empty ones too), a fractional or non-number `maxKeys`, multi-character separators, `options.decodeURIComponent`, a non-string input | `lib/querystring.js`'s scanner, now ported | `null` used as the literal separator `"null"`, `maxKeys` counted distinct keys, the custom decoder ignored, `parse(5)` gave `{5: ""}` |
| `querystring.stringify` of `NaN`/`Infinity`, `1e21`, `options.encodeURIComponent`, `null` separators; `escape({toString})` | empty, `1e%2B21`, the custom encoder, `&`/`=`, the `toString` result | `NaN`, `1e+21`, ignored, `"anull1"`, `[object Object]` |
| `qs.encode === qs.stringify`, `qs.decode === qs.parse` | `true` (`.name` `stringify`/`parse`) | distinct functions |
| `ReadableStream`, `WritableStream`, `TransformStream`, the reader/controller/strategy classes, `TextEncoderStream`, `TextDecoderStream`, `(De)CompressionStream`, `MessageChannel`, `BroadcastChannel`, the `Performance*` classes as globals | the module's constructors | `ReferenceError` |
| `for await (const c of readableStream)`, `stream.values({preventCancel})`, `break` out of it | iterates, then cancels the source (unless `preventCancel`) and releases the lock | `not async iterable` |
| `await reader.read()` | `{ done, value }` (that key order) | `{ value, done }` |
| a second `getReader()` / `getWriter()` | `ERR_INVALID_STATE` `Invalid state: ReadableStream is locked` | a bare `TypeError: ReadableStream is locked` |
| `TextEncoderStream` / `CompressionStream` chunks | `Uint8Array` | `Buffer` |
| `require('timers').promises`, `require('crypto').subtle` | the module / `webcrypto.subtle` | `undefined` |
| `require('dns').promises === require('dns/promises')`; `Object.keys(require('dns'))` | `true`; `promises` and no `promise*` internals | a fresh object per read; 17 internal `promiseLookup`… names advertised |
| `Object.keys` of `timers`, `dns`, `stream`, `readline`, `assert`, `path`, `crypto`, `EventEmitter` | includes `promises` / `strict` / `posix`,`win32` / `webcrypto`,`subtle` / the statics | omitted |
| `EventEmitter.captureRejections`, `usingDomains`, `captureRejectionSymbol`, `errorMonitor` (and `errorMonitor` listeners seeing an `error` first) | `false`, `false`, `Symbol.for('nodejs.rejection')`, a private symbol | absent |
| more than `getMaxListeners()` listeners on one event | one `MaxListenersExceededWarning` | silent — the cap was stored and never consulted |
| `process.emitWarning(msg)` then `console.log` | the log first; the warning on the next tick, with a `warning` event | printed inline; no event |
| `process.emitWarning(new Error('boom'))`, `emitWarning(5)` | `Error: boom`; `ERR_INVALID_ARG_TYPE` | `Warning: Error: boom`; printed `5` |
| `util.promisify(setTimeout)`, `(setImmediate)`, `(fs.exists)`, `(fs.read)`, `(dns.lookup)`, `(child_process.exec)` | the custom forms / multi-value results (`{stdout, stderr}`) | callback-last wrapping: `promisify(setTimeout)(5)` threw `"callback" argument must be of type function` |
| `util.promisify(f)` where `f[util.promisify.custom]` is set; `.name`/`.length`; `promisify(promisify(f))` | the custom function; `f`'s; the same function | ignored; `""`/`0`; a new wrapper |
| `util.styleText(['bold','red'], t)`, nested `styleText`, `#RRGGBB`, a bad `text`/`options`/`stream`, piped `stdout` | first format outermost, inner resets re-open, 24-bit color, node's errors, and NO escape codes when the stream would not colorize (`FORCE_COLOR` honoured) | reversed nesting, an inner reset ended the outer style, hex rejected, no validation, raw escapes written into pipes |

The two `examples/protolistings.js` / `examples/protomembers.js` lines that
count `Date.prototype` keep their v26.11.1 transcript: node v26.12.0 adds
`toTemporalInstant` (see the `Temporal` entry above), which node-js does not
have; re-blessing them would record a divergence as a target.

### Still open — found in round 17, not fixed

| Case | node | node-js |
|---|---|---|
| `fs.readSync(fd, big.subarray(2), 0, 2, 0)` | the bytes appear in `big` | they land in the subarray only — the documented no-aliasing Buffer model above, reached through a write-into-view API |

## FIXED in round 18 — microtask rounds and I/O callbacks, verified against node v26.12.1

| Case | node v26.12.1 | node-js (was) |
|---|---|---|
| `await null; process.nextTick(t); queueMicrotask(q)` inside an async function | `q` then `t` — `RunMicrotasks` drains the jobs the last job queues before the tick queue is serviced | `t` then `q`: the microtask round counted as finished once the queue looked empty at POP time, so the final job's own jobs lost to its ticks |
| `fs.stat(f, cb); Promise.resolve().then(p); process.nextTick(t)` | `t p cb` — the callback is a libuv completion in the poll phase | `t cb p`: every async `fs` callback (and `zlib`, `crypto.randomBytes`/`pbkdf2`/`scrypt`/`generateKeyPair`/`checkPrime`/`generatePrime`/`randomFill`, `child_process.exec`/`execFile`) was queued on the MICROTASK queue, FIFO with the promise jobs around it |
| inside that callback: `Promise.resolve().then(p2); process.nextTick(t2)` | `t2 p2` — a macrotask callback is followed by `processTicksAndRejections`, ticks first | `p2 t2` |

`JsHost::queue_io_callback` is the I/O-completion queue: the loop runs one
callback per turn after the microtask checkpoint and ahead of the timers, so a
full checkpoint follows each callback. Two completions keep the order they were
started in; in node that order is a thread-pool race. Pinned by
`tests/timers.rs` (three tests, each verified to fail on the previous build).

## FIXED in round 19 — verified against node v26.12.0

Pinned in `examples/emitteronce.js`, `examples/parseargs.js`,
`examples/fdargs.js`, `examples/filehandle.js`, `examples/filehandleargs.js`,
`examples/filehandlestreams.js` and `tests/es_parity.rs`
(`a_double_dash_ends_the_runtime_flags_and_is_in_neither_list`); each fix
was re-broken alone and the record went red.

| Case | node | was |
|---|---|---|
| `e.once(t, f); e.rawListeners(t)[0]` | node's `_onceWrap` wrapper (`name` `wrapper`, `.listener === f`); `listeners()` unwraps it | `f` itself — once-listeners were stored unwrapped beside a marker list |
| `e.once(t, f); e.on(t, f); e.removeListener(t, f)` | the LAST match goes (the `on` one) | the first |
| `e.listenerCount(t, f)` | counts `f`'s registrations, a wrapper counting for what it wraps | the second argument was ignored |
| the `removeListener` event for a once-listener | `list.listener` for a lone listener, the wrapper itself in a longer list | never emitted for a once-listener firing |
| `e.removeAllListeners([t])` with a `removeListener` listener | each removal announced, LIFO, `removeListener`'s own list last | the lists were dropped silently |
| `e.once(t, g); const w = e.rawListeners(t)[0]; w(); w(); e.emit(t)` | `g` runs once and the wrapper has removed itself | `w` was `g`, so it ran three times (the two direct calls removed nothing) |
| `util.parseArgs({ tokens: true })` | the token stream | no `tokens` key — `parse_args` was a reimplementation; it is now a port of `lib/internal/util/parse_args` (`parse_args.js` + `utils.js`) |
| `parseArgs` config validation (`args`, `strict`, `options.x.type`/`short`/`multiple`/`default`) | node's `ERR_INVALID_ARG_TYPE` / `ERR_INVALID_ARG_VALUE` | none |
| `parseArgs({ args: ['--foo', '-x'], options: { foo: { type: 'string' } } })` | `ERR_PARSE_ARGS_INVALID_OPTION_VALUE` "argument is ambiguous" | `foo: '-x'` |
| `parseArgs` `-abc` in non-strict mode, `--__proto__`, `values`' prototype, the unknown-option hint under `allowPositionals` | node's expansion, ignored, `null`, the `'-- "--x"` hint | errored, stored, `Object.prototype`, no hint |
| `node -e src -- --foo x` | `--` ends the runtime's options and is in neither `execArgv` nor `argv` | `--` and `--foo` landed in `execArgv` |
| `fs.writeSync(fd, data, position)`, `writevSync(fd, bufs, position)` | `pwrite`: the descriptor's offset does not move | `seek` + `write`, moving it |
| any OS error Rust's `ErrorKind` does not single out (`EBADF`, `ELOOP`, `ENAMETOOLONG`, `EXDEV`, …) | its own code, libuv message and the platform errno | `EIO: i/o error`, errno `-5`; `ENOTEMPTY`'s errno was hard-coded to macOS's 66 |
| a failed `writevSync` / `readvSync` | `syscall` `write` / `read` | `writev` / `readv` |
| `fs.fchmodSync(fd, '640')`, `chmodSync(p, '600')` | octal strings (`parseFileMode`) | `'644'` read as decimal: permissions 0o1204 |
| a bad `fd` (`'x'`, `1.5`, `-1`, `2**31`, `null`) to every descriptor call, sync or callback | `ERR_INVALID_ARG_TYPE` / `ERR_OUT_OF_RANGE`, thrown synchronously | `EBADF` — or, for `readSync('x', buf)`, a read of stdin (`'x'` → descriptor 0) |
| `writeSync(fd, {})`, `writeSync(fd, 5)`, an `offset`/`length` past the buffer | `ERR_INVALID_ARG_TYPE` / `ERR_OUT_OF_RANGE` | wrote the 15 bytes of `[object Object]` / `"5"` / clamped |
| `ftruncateSync(fd, 'x')`, `fchownSync(fd, 'a', 1)`, `futimesSync(fd, 'x', 1)`, `readvSync(fd, 'x')`, `writevSync(fd, [1])`, a bad `mode` | node's validators | accepted (`NaN` → 0, or nothing written) |
| `fs.openSync(p, 'zz')`, `openSync(p, {})`, `openSync(p, 1.5)` | `ERR_INVALID_ARG_VALUE` / `ERR_OUT_OF_RANGE` | opened read-only |
| `openSync(p, 'wx', 0o640)`, `openSync(p, fs.constants.O_RDONLY)`, `'as+'` | the mode honoured, numeric flags, `O_SYNC` | `mode` ignored, a number read as `'r'`, `as`/`as+`/`sa`/`sa+` read-only |
| `fs.utimesSync(p, date, date)`, `futimesSync(fd, date, date)` | the `Date`'s time | the epoch: the `Date` converted through `ToNumber` of the object, which is `NaN` |
| a path that is a number, `{}`, `undefined`, contains NUL, or is a `Uint16Array` | `ERR_INVALID_ARG_TYPE` / `ERR_INVALID_ARG_VALUE` (`getValidatedPath`, with `src`/`dest`/`oldPath`/`newPath`/`existingPath`/`target` named) | stringified and opened: `ENOENT … '5'` |
| a `file:` URL, a Buffer or a `Uint8Array` as a path | its path | `[object Object]` |
| `fileURLToPath('file://host/x')`, `'file:///a%2Fb'` | `ERR_INVALID_FILE_URL_HOST` / `ERR_INVALID_FILE_URL_PATH` | the host dropped, `%2F` decoded to `/` |
| `fs.existsSync({})`, `existsSync(new URL(...))` | `false` / the URL's file | `false` / `false` |
| `fs.createReadStream(null, { fd })`, `createWriteStream(null, { fd, autoClose: false })` | the descriptor, no `open`/`ready`; `autoClose: false` leaves it open and emits no `close` | opened the path argument (`'null'`); always closed the descriptor |
| `require('fs/promises').open(p)` | a `FileHandle` | `open is not a function` |

`FileHandle` (`src/stdlib/fs_filehandle.js`) is a port of the class in node's
`lib/internal/fs/promises.js` over the synchronous descriptor calls: `fsCall`'s
closed-handle `EBADF` (with the operation as `syscall`), the reference count
that makes `close()` wait for an operation in flight, the `read`/`write`
argument forms and their null-prototype results, `readFile`/`writeFile`/
`appendFile` from the current position (also through
`fsPromises.readFile(handle)`), `readv`, `writev`, `stat`, `truncate`,
`chmod`, `chown`, `utimes`, `sync`, `datasync`, `readLines`,
`createReadStream`/`createWriteStream` (which close the handle) and
`Symbol.asyncDispose`. Not modelled: `getAsyncId`, `readableWebStream`, the
transfer symbols, `options.signal`.

`util.@@nodeError` is the hidden builtin through which these JavaScript ports
raise node's coded errors (`ERR_INVALID_ARG_TYPE`, `ERR_INVALID_ARG_VALUE`,
`ERR_OUT_OF_RANGE`, any `ERR_*` as a `TypeError`).

### Still open — found in round 19, not fixed

| Case | node | node-js |
|---|---|---|

## FIXED in round 20 — verified against node v26.12.0

Pinned in `examples/finallythrow.js`, `utilnamespace.js`, `promisifycustom.js`,
`existsdeprecation.js`, `statsshape.js`, `fspromiseorder.js`,
`coremodulearity.js` and `readstreamwindow.js`; each fix was re-broken alone
and its record went red.

| Case | node | was |
|---|---|---|
| `try { throw o } finally { try { throw 2 } catch {} }` — any exception leaving a `finally` whose body threw and caught one of its own (sync, generator `throw()`, awaited rejection) | `o` itself | a NEW error synthesized from the message: `e !== o`, `.code` and every other property gone, an awaited rejection's message prefixed `Uncaught Error:` — the finalizer's own handled throw cleared the pending value, and `b_try` rethrew from the message string |
| `Object.keys(require('util'))`, `Object.keys(process)` | no dotted keys | `types.isMap` … `types.isAsyncFunction`, `hrtime.bigint` — dispatch paths into a member's namespace listed as keys |
| `typeof util.types`, `String(util.types)` | `'object'`, `[object Object]` | `'function'`, `[object Function]` |
| `setTimeout[util.promisify.custom]`, `setImmediate[…]`, `fs.exists[…]`, `child_process.exec[…]`/`execFile[…]`, `stream.pipeline[…]`/`finished[…]`, and `c in fn` | the custom form — the same function `util.promisify(fn)` returns (`timers/promises.setTimeout`, `stream/promises.pipeline`, …) | `undefined` / `false` |
| `require('timers').setTimeout === setTimeout` (and the other five timer functions) | `true` | `false` |
| `fs.existsSync({})`, `existsSync(5)` | `false` and a one-time `DEP0187` DeprecationWarning (a NUL string warns nothing) | `false`, silent |
| `fs.statSync(p, { bigint: true })`, `lstatSync`, `fstatSync`, `fs.stat`, `fsPromises.stat` | `BigIntStats`: BigInt fields, whole-millisecond `*Ms`, nanosecond `*Ns` | Numbers, no `*Ns` |
| `util.inspect(fs.statSync(p))` | `Stats { …, Symbol(partialAtimeNs): … }` (the four sub-ms remainders are own symbol-keyed properties) | `{ … }` |
| `typeof stat.isFile`, `stat instanceof fs.Stats`, `dirent instanceof fs.Dirent`, `Object.keys(fs)` | `'function'`, `true`, `true`, includes `Stats`/`Dirent` | `'undefined'` (callable but not readable), `fs.Stats` absent |
| `fsPromises.readFile(p).then(r); Promise.resolve().then(m)` | `m` first — the promise settles when the work completes on the loop | `r` first: the promise was settled inside the call. It now settles from the poll-phase queue (`JsHost::queue_io_native`) |
| `require('fs').readFileSync.length`, `util.format.length`, any core-module function's `length` (and `name`, e.g. `url.format` is `urlFormat`) | the function's arity | `undefined` |
| `fs.createReadStream(p, { start, end, highWaterMark })`, `stream.bytesRead` | the inclusive window, one `data` per `highWaterMark` bytes, a StringDecoder across chunk boundaries, `bytesRead` counted; bad `start`/`end` throw synchronously | the whole file as one chunk; `bytesRead` undefined |

The core-module arities come from a NEW generated table, `src/core_arity.rs`,
written by `cargo run --bin gen-core-arity` (`src/bin/gen_core_arity.rs`)
from the reference binary. It is separate from `src/arity.rs` on purpose:
regenerating `src/arity.rs` from node v26.12.0 would add
`Date.prototype.toTemporalInstant`, which node-js does not implement and which
would change the two `Date.prototype` transcript lines held at v26.11.1
(above). `src/arity.rs` is therefore NOT regenerated in this round.

Also in round 20 (verified against node v26.12.1, which the reference binary
was upgraded to mid-round), pinned in `examples/perfinstance.js`,
`webstreamaccessors.js`, `cryptoglobals.js` and `filehandleweb.js`:

| Case | node | was |
|---|---|---|
| `performance instanceof Performance` (and `EventTarget`), `Object.getPrototypeOf(performance)`, `performance.constructor`, `Object.prototype.toString.call(performance)`, `Object.keys(performance)`, `performance.hasOwnProperty('now')`, `performance.now === Performance.prototype.now` | `true`, `Performance.prototype`, `Performance`, `[object Performance]`, `[]`, `false`, `true` | `false`, `undefined`, …, `[object Object]`, every method as an own key |
| `new Performance()`, `Performance()` | `ERR_ILLEGAL_CONSTRUCTOR`; `Class constructor Performance cannot be invoked without 'new'` | "not a constructor"; "not a function" |
| `Object.prototype.toString.call(process)` | `[object process]` | `[object Object]` |
| `Crypto`, `CryptoKey`, `SubtleCrypto` | the WebCrypto classes: `crypto instanceof Crypto`, `crypto.subtle instanceof SubtleCrypto`, brands, inherited members, the brand-checked `subtle` getter, illegal construction | absent (`ReferenceError`) |
| a bareword call of a lazily-bound global that is not itself a builtin key (`SubtleCrypto()`) | the same as calling what the read gives | `ReferenceError` |
| `ReadableStream.prototype.locked`, `WritableStream.prototype.locked`, `TransformStream`'s and the codec streams' `readable`/`writable`/`encoding`/`fatal`/`ignoreBOM` | prototype getters; `Object.keys(stream)` is `[]`; a foreign receiver is `ERR_INVALID_THIS` | own data properties of every instance |
| `fsPromises.readFile(p, { signal })`, `writeFile`, `appendFile`, `fh.readFile`/`writeFile`/`stat({ signal })` | `options.signal` validated; an aborted one rejects with `AbortError` (`ABORT_ERR`, the reason as `cause`) | ignored |
| `fh.getAsyncId()`, `fh.readableWebStream([{ autoClose }])` | a number; a stream of the file's bytes, refusing a closed, closing or already-locked handle | absent. The stream is delivered as a DEFAULT stream of `Uint8Array` reads of up to 16384 bytes, which is what a default reader of node's byte stream receives; byte streams themselves are open (below) |

### Still open — found in round 20, not fixed

| Case | node | node-js |
|---|---|---|
| `Object.getOwnPropertyNames(SubtleCrypto.prototype)` | every WebCrypto method (`encrypt`, `sign`, `importKey`, …) | `digest` only — the one implemented |
| `Object.getOwnPropertyNames(Performance.prototype)` | also `toJSON`, `timeOrigin`, `nodeTiming`, `markResourceTiming`, … | the implemented methods only |

## FIXED in round 21 — verified against node v26.12.1

Pinned in `examples/funcprototypes.js`, `stdiofds.js`, `eventson.js`,
`execchild.js` and `nsinspect.js`; each fix was re-broken alone and its
record went red.

| Case | node | was |
|---|---|---|
| `util.inspect(require('path'))`, any core-module namespace | a plain object of its members, `path.posix` as `[Circular *1]` | `Object [path] {}`. A namespace is now inspected through a snapshot object built before the render (the render runs under the host borrow and cannot read member values) |
| `Object.keys(require('path'))`, `os`, `fs`, `dns`, … | node's order, value exports (`sep`, `EOL`, `constants`, the `dns` codes) included | dispatch order, value exports missing. The order is measured (`CORE_KEYS`); the value exports are the static `namespace_values` lists, which `is_method` also answers |
| `fs.readFileSync.prototype` (any core function written as `function`) | `{ constructor: fn }`, writable, non-enumerable, non-configurable | absent — measured per function (`CORE_PROTOTYPED`) |
| `util.aborted.length`, `crypto.getRandomValues.length`, `assert.strict.name`/`length` | `2`, `1`, `strict`/`0` | `undefined` — two are accessor exports the generator skipped, one is keyed `assertStrict` here |
| an anonymous builtin (`os.freemem`) | `[Function (anonymous)]` | `[Function: ]` |
| `fs.writeSync(1, s)`, `fs.fstatSync(0)`, `readSync(0, …)`, `fstat(1, cb)` | the process's stdio descriptors | `EBADF` — only descriptors node-js opened were known |
| `fs.fsyncSync(1)` on a pipe | `EINVAL` (libuv: `F_FULLFSYNC`, then `F_BARRIERFSYNC`, then `fsync`) | `EBADF` |
| `stat.isCharacterDevice()`, `isFIFO()`, `isBlockDevice()`, `isSocket()` (Stats and Dirent) | the real file type | always `false` |
| `events.on(emitter, event[, options])` | an async iterator (ported from `lib/events.js`: `error`, `close`, `signal`, watermarks, EventTarget sources) | absent |
| `child_process.exec(cmd[, cb])` | the `ChildProcess`; the callback is its first `close` listener | `undefined`, so `promisify(exec)(cmd).child` was missing |
| `child instanceof EventEmitter`, a `net.Socket`, a `net.Server` | `true` | `false` |

### Still open — found in round 21, not fixed

| Case | node | node-js |
|---|---|---|
| `parity-scripts/stdlib/40_event_target.js` | — | the REFERENCE is non-deterministic here: node itself prints `after` before or after the uncaught-exception line run to run (measured 6/10 and 4/10), so the harness reports it intermittently |

Also in round 21, pinned in `examples/protoshape.js`:

| Case | node | was |
|---|---|---|
| `Object.getOwnPropertyNames(ReadableStream.prototype)` and the other modelled class prototypes | node's order (measured: `CLASS_PROTO_ORDER`) | methods first, accessors after |
| a reader's `closed`, a writer's `closed`/`desiredSize`/`ready`, a controller's `desiredSize`/`byobRequest`, a strategy's `highWaterMark` | prototype getters | own data properties |
| a native accessor's getter `name` (`ReadableStream.prototype` `locked`, `AbortSignal.prototype` `aborted`) | `get locked` | `@get@locked` |
| `ReadableStream.prototype.getReader.length` and every modelled class method's `length` | the arity (measured: `CLASS_PROTO_ARITY`) | `undefined` |
| `performance.clearResourceTimings()`, `setResourceTimingBufferSize(n)`, `Performance.prototype.timeOrigin` | methods (no-ops for a process that records no resource timings, which node-js never does) and an accessor | absent; `timeOrigin` an own value |

Also in round 21, pinned in `examples/alspropagation.js`, `stringdecoderstate.js`,
`ossurface.js` and `rlinterface.js`:

| Case | node | was |
|---|---|---|
| an `AsyncLocalStorage` store inside `setTimeout`/`setInterval`/`setImmediate`/`nextTick`/promise jobs/`await`/I/O and `fs/promises` callbacks started in `run` (or after `enterWith`) | the store (node's `AsyncContextFrame`) | `undefined` — only synchronous code saw it. Every queued task, timer and promise reaction now carries the frame it was scheduled in (a reaction: the frame `.then`/`await` registered in, not the resolver's) |
| `AsyncLocalStorage.snapshot()`, `AsyncLocalStorage.bind(fn)`; `AsyncResource#runInAsyncScope`/`bind`, `AsyncResource.bind` | run in the frame captured at creation | absent / ran in the caller's |
| `new StringDecoder('nope')` | `ERR_UNKNOWN_ENCODING` | accepted, `encoding` `'nope'` |
| `decoder.text(buf, offset)`, `decoder.lastNeed`/`lastTotal`/`lastChar` | the method and the held-back state as prototype getters | absent |
| `os.userInfo()` | the password-database entry (`uid, gid, username, homedir, shell`); Buffers under `{ encoding: 'buffer' }` | uid/gid `-1`, fields from `$USER`/`$HOME`/`$SHELL`, `encoding` ignored |
| `os.getPriority(1.5)`, `os.setPriority(0, 20)`, `os.setPriority(999999, 0)` | `ERR_OUT_OF_RANGE`; `SystemError [ERR_SYSTEM_ERROR]` with `info`/`errno`/`syscall` | coerced and answered silently |
| `` `${os.arch}` ``, `os.freemem + 0` (the `os` value functions) | the value — they carry a `[Symbol.toPrimitive]` | the function's source text |
| `fs.constants === fs.constants`, `=== require('fs/promises').constants`; `os`/`crypto`/`zlib`/`http2`/`buffer`/`perf_hooks` `constants`; `require('constants')` | one object | a new object per read |
| `Object.isFrozen(os.constants.signals)` | `true` | `false` |
| `rl.question(q)` / `rl.prompt()` with no `output` | write nothing | wrote to the process's stdout |
| a non-terminal `rl.write('x\n')` | input: a `line` event, the pending question answered | written to the output |
| `rl.terminal`, `rl.line`, `rl.input`, `rl.output`, `rl.closed` after `close()` | instance fields | `undefined` |

Still open, found here:

| Case | node | node-js |
|---|---|---|
| `require('node:test')` | the test runner (`test`, `describe`, `it`, `mock`, reporters) | `Cannot find module` |
| `SubtleCrypto.prototype` | every WebCrypto method | `digest` only — WebCrypto itself is not implemented |
| `Performance.prototype.toJSON`, `nodeTiming`, `markResourceTiming`, `onresourcetimingbufferfull` | members | absent (`nodeTiming`'s bootstrap milestones are not recorded) |
| `u = new URL('http://localhost/x'); u.protocol = 'file'` | `file://localhost/x` | `file:///x`: the `url` crate refuses every change to `file`, so node-js applies it by re-parsing, and file-host parsing empties a `localhost` host that the setter keeps |
| `parity-scripts/stdlib/37_spawn_events.js` | — | the REFERENCE is non-deterministic (node printed a different interleaving 1 run in 12) |

## FIXED in round 22 — verified against node v26.12.1

Pinned in `examples/asynciteratorproto.js`, `timerdeadlines.js`,
`webstreampull.js`, `bytestreams.js`, `webstreampipe.js`,
`coresymbolprops.js`, `accessorexports.js`, `emitterproto.js` and
`urlprotocolfile.js`; each fix was re-broken alone and its record went red.

| Case | node | was |
|---|---|---|
| `Object.getPrototypeOf(Object.getPrototypeOf(async function* () {}).prototype)` | `%AsyncIteratorPrototype%`, with `[Symbol.asyncIterator]` and `[Symbol.asyncDispose]` | `null`: `GeneratorFunction.prototype.prototype` did not exist |
| `Object.getPrototypeOf(f())`, `f() instanceof f`, a method added to `f.prototype` (a `function*`) | `f.prototype`, `true`, reachable | unlinked; `false`; `not a function` |
| `f.prototype` of a generator function | no `constructor`, inheriting `%GeneratorPrototype%` | a `constructor`, inheriting `Object.prototype` |
| `%GeneratorPrototype%.next.call({})`, the async form | `Method [Generator].prototype.next called on incompatible receiver #<Object>`; a rejection | absent |
| `util.inspect(asyncGen())` | `Object [AsyncGenerator] {}` | `Object [Generator] {}` |
| a 5 ms timer scheduled at 10 ms against a 60 ms timer scheduled at 0 | deadline order | every short timer first: the virtual clock ordered by delay alone, so an `AbortController` timeout racing a polling `pull` never fired |
| `ReadableStream` with an async `pull` | `pull` awaited; called again only while `desiredSize > 0` | called synchronously, never awaited |
| `new ReadableStream({ type: 'bytes' })`'s `byobRequest`, `getReader({ mode: 'byob' })`, `read(view, { min })`, `respond`, `autoAllocateChunkSize` | node's byte streams | `byobRequest` `null`; no BYOB machinery |
| `fh.readableWebStream()` | a byte stream (BYOB-readable, 16384-byte auto-allocated reads), cancelled when the handle closes | a default stream |
| `pipeTo(dest, { preventClose, signal })`, a writer's `desiredSize`/`ready` under a `highWaterMark`, a source error aborting the destination | node's | drained synchronously, the options ignored |
| `CountQueuingStrategy.prototype.size` | a getter returning the size function | a method |
| `require('stream/web').ReadableStreamTee(stream, cloneForBranch2)` | the module's 18th member | absent |
| `ReadableStream()`, `require('stream/web').WritableStream()` | `Class constructor … cannot be invoked without 'new'` | `is not a function` |
| `util.inspect(os.freemem)`, `util.inspect(setTimeout)` (any core function with symbol-keyed members; measured: `CORE_SYMBOL_PROPS`) | `[Function (anonymous)] { Symbol(Symbol.toPrimitive): … }`, `Symbol(nodejs.util.promisify.custom): [Getter]` | the bare function |
| `Object.getOwnPropertySymbols(setTimeout)`, its descriptor | `[ Symbol(nodejs.util.promisify.custom) ]`; an enumerable, non-configurable getter named `get` | `[]`; a writable data property |
| `o.propertyIsEnumerable(sym)` for any symbol-keyed property | its `enumerable` | `false` — the symbol's display string was looked up |
| core-module exports node defines as accessors (`timers.promises`, `crypto.webcrypto`, `events.defaultMaxListeners`, …; measured: `CORE_ACCESSOR_EXPORTS`) | an accessor descriptor (getter/setter names measured); `[Getter]` / `[Getter/Setter]` under inspect | a data property holding the value |
| `http.globalAgent === http.globalAgent` (and `https`) | `true` | `false` — a new Agent per read |
| `u = new URL('http://a/'); u.protocol = 'file'` (any special URL without credentials or a port) | `file://a/` | unchanged — the `url` crate refuses every change to `file` |
| `EventEmitter.prototype.on` (any of its methods), `EventEmitter.prototype.on === EventEmitter.prototype.addListener` | the method; `true` | `undefined` while `getOwnPropertyNames` listed the name |
| `Object.getOwnPropertyNames(EventEmitter.prototype)`, `Object.keys` | node's order with `_events`, `_eventsCount`, `_maxListeners` (measured: `CLASS_PROTO_ORDER`) | the method list alone |
| `Object.getPrototypeOf(new EventEmitter()) === EventEmitter.prototype` when the prototype is read first | `true` | `false` — a namespace handle until the first emitter built the real object |
| `child.on === EventEmitter.prototype.on`, a `net.Server`'s, and every other inherited emitter method (measured: `EMITTER_OVERRIDES`) | `true` — while a `net.Socket`'s `on`/`addListener`/`removeListener` stay its own, as node's Readable overrides them | `false`: each class prototype carried its own copies |

The streams are `src/stdlib/webstreams.js`: node's `lib/internal/webstreams/`
`util.js`, `queuingstrategies.js`, `writablestream.js`, `readablestream.js`,
`transformstream.js` and `encoding.js` unchanged, wrapped as modules behind a
prelude that supplies the `primordials`, the error codes (built through
`util.@@nodeError`, which now takes a `:<Class>` suffix for
`ERR_INVALID_ARG_VALUE.RangeError` and the other class variants), the
validators, and V8's promise state (`util.@@promiseState`, for
`isPromisePending`). The native reimplementation in `stream_web.rs` is gone.

### Still open — found in round 22, not fixed

| Case | node | node-js |
|---|---|---|
| `CompressionStream`/`DecompressionStream` output chunking | a chunk per zlib flush (gzip of a short input: a 10-byte header, then the rest) | one chunk when the writable closes: node builds these over its Duplex adapters (`internal/webstreams/adapters`), which are not ported, so the codec runs over the whole input |
| transferring a stream (`structuredClone(rs, { transfer: [rs] })`, `postMessage`) | the stream moves | not modelled: the transfer symbols exist, nothing calls them |
| `util.inspect(Object.getPrototypeOf(function* () {}))` | `Function [GeneratorFunction] {}` | `Object [GeneratorFunction] {}` |
| `TextEncoderStream` given a surrogate pair split across two chunks | one 4-byte sequence | two U+FFFD — a lone surrogate has no Rust `String` representation (the known boundary above) |
| `require('child_process').ChildProcess` | the class | `undefined` |
| `Object.getOwnPropertyNames(ChildProcess.prototype)` | `constructor, spawn, kill, ref, unref` | `send` and `disconnect` too (node adds them to an IPC child only), no `spawn` |
| `Reflect.ownKeys(setTimeout)`, `Reflect.ownKeys(require('timers').setTimeout)` | includes `prototype` | omits it: both are the builtin keyed `setTimeout`, and `CORE_PROTOTYPED` keys the function `timers.setTimeout` |

## ES modules (ECMA-262 §16.2) — implemented, verified against node v26.12.1

Static `import`/`export`, live bindings, cycles, namespace objects, top-level
`await`, `import()`, `import.meta`, format detection, node's ESM resolver and
CommonJS interop in both directions. `tests/esm.rs` pins each against the
reference (`ESM_REFERENCE_NODE=$(which node) cargo test --test esm` runs the
same files through node to re-capture the expectations).

How it is built, so the divergences below can be read against it:

- `parser::parse_module` parses with the Module goal (strict, top-level
  `await`, `import.meta`, the declarations). `esm::analyze` derives the
  record's static fields (16.2.1.6.1) and the module early errors.
- `esm::lower` turns the body into ONE ordinary function,
  `(function [*] (%imp, %meta, %reg) { %reg([getters]); [yield;] body })`.
  Its scope is the module environment: hoisted functions exist on entry,
  `let`/`const`/`class` sit in their dead zone. Each export is registered as
  a getter closure over that scope (a live binding); each reference to an
  import becomes `%imp[k]()`. A module in an import cycle is built as a
  generator so its prologue can run before any module of the cycle evaluates.
- `esm_loader.js` ports Link/InnerModuleLinking, ResolveExport,
  GetExportedNames, the namespace exotic object (a `Proxy` over a sealed
  null-prototype target), Evaluate/InnerModuleEvaluation and the async
  evaluation steps. CommonJS, JSON and core modules are synthetic records.
- An entry left suspended when the loop drains is searched as V8's
  `InnerGetStalledTopLevelAwaitModule` searches it; each module stalled in
  its own body is reported at the `await` it is suspended in, which the
  driver records on the body's result promise.

Still open:

| Case | node | node-js |
|---|---|---|
| direct `eval('x')` in module code, `x` an import | the import's value | `x is not defined` — an import binding is a rewritten reference, not a name in the scope `eval` searches. For the same reason `eval('require')` finds this runtime's lazily-bound `require` instead of throwing |
| deep recursion inside a module that uses top-level `await` | node's stack | the body is an async function, which this runtime runs on a 16 MiB coroutine stack: a debug build overflows near 200 frames there — the same as inside any `async function` in a CommonJS script (measured: `deep(200)` fails in both, `deep(2000)` passes in a module WITHOUT top-level `await`) |
| a read of an imported binding | a direct binding access | one extra closure call (`%imp[k]()`): 300k calls of an imported function took 2893 ms against 1947 ms for a local one (debug build) |
| `import * as p from 'process'` (and other core modules) `Object.keys(p)` | every key `Object.keys(process)` lists in node (84) | the keys this runtime enumerates (47). A named import of a member it does not list but that reads back defined (`import { argv } from 'process'`) still links |
| core-module named exports | a snapshot, refreshed by `module.syncBuiltinESMExports()` | read from the module object on each access |
| `require()` of an ES module that is still evaluating (a cycle through `require`) | `ERR_REQUIRE_CYCLE_MODULE` | the namespace, partially evaluated |
| `--import`, `--loader`, `module.register` hooks; `data:` URLs; `--input-type`; WebAssembly and source-phase imports | supported | absent |
| `--dump-ast`, `--dump-bytecode`, `--disasm`, `--tiers`, `--build`, `--dap` on a module file | — | parse the file as a script |
| the bytecode cache | — | module files are compiled on every run; only scripts are cached |

## Uncaught exceptions and stack frames — round 23, verified against node v26.12.1

Pinned in `tests/fatal_report.rs`, each expectation node's stderr with its
`node:internal/…` frames removed.

An exception that ends the process prints what node's `ReportFatalException`
(`src/node_errors.cc`) prints: the source arrow (`file:line`, the source line,
a `^` under the raise), a blank line, `util.inspect(err, { customInspect: false,
depth: 5 })` — the stack plus any own properties — a blank line and
`Node.js <version>`. A thrown primitive gets the leading blank line and the
`(Use \`node --trace-uncaught ...\`)` hint; a non-error object thrown from a
file gets the arrow behind a blank line. The `exit` listeners run first, as in
node. `err.stack` frames read `at f (file:line:col)`, `at new C (…)`,
`at Type.m (…)`, `at get g (…)`, and the bare `at file:line:col` of an
anonymous function or an `[eval]` / ES-module top level.

How it is built: the parser gives calls, `new`, member and index accesses and
statements a source position (`ast::Pos`); the compiler stores it in the
`lines` entry of the op that performs it (statements fill the rest), and
`load_merged_from` rebases it into the host's source address space, where
`JsHost::source_location` resolves it against the script's text and its
origin (absolute path, `file://` URL, `[eval]`, `[stdin]`). The call ops and
property accesses record their position (`host::set_op_pos`), so each frame
knows where it is.

| Case | node | was |
|---|---|---|
| `function f() { throw new TypeError("boom") } f()` | the arrow at `throw`, `TypeError: boom`, `at f (file:2:9)`, `at Object.<anonymous> (file:5:1)`, `Node.js v…`; exit 1 | `node: Uncaught Error: boom` — the class name lost too |
| `throw 5`, `throw "s"` | blank line, arrow, `5`, the `--trace-uncaught` hint | `node: Uncaught 5` |
| `null.x`, `o.f()` on a non-function | the arrow under the property | `node: TypeError: …`, no arrow |
| an error with own properties | the stack, then `{ code: 'E1' }` | the message only |
| an unhandled rejection, an ES module's evaluation error | the arrow where the error was created (`new`) | the message only |
| a required module's throw | the module's own `file:line`; its frames `Object.<anonymous>` | the message only |
| a SyntaxError in the entry file, a required file or an ES module | the arrow under the offending token | the message, plus a `while loading <file>` line for a required file |
| a lexer error (`"\xZ1"`, `1__0`, an unterminated string), an early error (`let a; let a`, a body redeclaring a parameter or a catch parameter, a redeclared destructured name or class), `({ a = 1 })` outside a pattern | the range V8 reports underlined: the token or escape, the redeclaring name, the whole class, `a = 1`; an empty range at the end of the input | the message only; a redeclaration inside a function body or a catch block, and a shorthand initializer inside a binding default, were not reported at all |
| `new Error().stack` | `    at f (file:line:col)` per frame | `    at f` — no location; anonymous functions printed as an empty name |
| `this` at a required module's top level | `module.exports` | `globalThis` |
| `node --lsp` diagnostics for a syntax error | on the offending token | on the first line of the file |

### Still open — found in round 23, not fixed

| Case | node | node-js |
|---|---|---|
| a timer callback's frame | `at Timeout._onTimeout (…)`, `at Timeout.tick [as _onTimeout] (…)` | `at file:line:col` / `at tick (…)` — a timer callback is not called on a `Timeout` object here |
| an anonymous function stored as a method, a method called under another name | `at F.s (…)`, `at Object.named [as m] (…)` | `at F.<anonymous> (…)`, `at Object.named (…)` — a frame does not know the property its function was found under |
| an async function after an `await` | its caller as `at async caller (…)` | the caller frame is absent (V8's async stack traces are not modelled) |
| native frames | `at Array.map (<anonymous>)`, `at JSON.parse (<anonymous>)` | absent: native functions push no frame |
| node's own frames | `at Module._compile (node:internal/…)` … | absent: the runtime has no such JS |
| a `ReferenceError` inside `return x` / `if (x)` | the arrow at `return` / `if` (V8's statement position) | the arrow at `x`: an identifier has no position, so it is found by name from its statement |
| `a = 2` to a `const`, `` `${sym}` `` | the arrow at `=` / the template | the arrow at the statement start |
| an error a getter, `valueOf` or iterator `next` raised from inside an operator other than a call or property access | the operator's position | the position of the frame's previous call or property access |
| a SyntaxError inside a template field (`` `a${1 +}` ``) | `Unexpected token '}'` at the `}` | `Unexpected end of input` past it — the field is parsed on its own |
| `JSON.parse("{")` uncaught | an arrow into `<anonymous_script>` | the arrow at the call |
| `node -e` with a SyntaxError | an `Expression expected` line from node's TypeScript fallback | no such line |
| stderr is a terminal | the inspected error in colour | no colour: `util.inspect` has none |
| `Object.setPrototypeOf(err, null)` thrown | `[Error: null prototype]: x` and its stack | `[Object: null prototype] {}` — `util.inspect` does not recognise the error |
| `process.version` / the report trailer | `v26.12.1` | `v26.5.0`, the version this runtime reports |

## FIXED in round 23 — Buffer backing store, verified against node v26.12.1

Pinned in `examples/bufferbacking.js`; each fix was re-broken alone and its
record went red.

| Case | node | was |
|---|---|---|
| `Buffer.from('ab').buffer`, `Buffer.alloc(4).buffer`, `zlib.gzipSync(x).buffer` — any Buffer's `.buffer` | the backing `ArrayBuffer`, sharing the Buffer's bytes both ways | `TypeError: Method get TypedArray.prototype.buffer called on incompatible receiver`: a Buffer owned a private byte array with no `ArrayBuffer` behind it |
| `w = Buffer.from(ab, 3, 4)`: `[...w]` was right, but `w.map`, `Object.keys(w)`, `w.hasOwnProperty(4)`, `getOwnPropertyDescriptor(w, 0)`, `` `${w}` ``, `inspect`, `w.reverse()`/`fill()`, `crypto.getRandomValues(w)`, and the byte readers of `fs`/`net`/`http`/`http2`/`https`/`tls`/`dgram` | the 4-byte window | the WHOLE store: each read `@@bytes` from offset 0 to its end, and the in-place writers wrote from the store's origin (`getRandomValues` replaced the store with the window's length) |
| `buf.subarray(1, 3)` / `buf.slice(1, 3)` | a window onto the same memory (a write shows in the parent) | a copy |
| a Buffer whose `ArrayBuffer` was transferred: `length`, `buf[0]`, `[...buf]` | `0`, `undefined`, `Cannot perform %TypedArray%.prototype.values on a detached …` | the old length and bytes: `detach` swapped in a new empty store, which the Buffer did not hold |

## FIXED in round 23 — built-in iterator prototypes, verified against node v26.12.1

Pinned in `examples/iteratorprotos.js`; each fix was re-broken alone and its
record went red (a hook in `prototype_of` that the sabotage showed was never
reached — every iterator is linked when allocated — was deleted).

| Case | node | was |
|---|---|---|
| `Object.getPrototypeOf(Object.getPrototypeOf([].values())) === Iterator.prototype` (and a Map, Set, String, RegExp-string, typed-array, Buffer or `arguments` iterator) | `true`: each inherits `%ArrayIteratorPrototype%` / `%MapIteratorPrototype%` / `%SetIteratorPrototype%` / `%StringIteratorPrototype%` / `%RegExpStringIteratorPrototype%`, which owns `next` (length 0) and a non-writable `Symbol.toStringTag` | `false`: an array iterator reported `Iterator.prototype` itself; a Map/Set iterator a generic native prototype with `constructor` and no tag |
| `[].values() instanceof Iterator`, `''[Symbol.iterator]() instanceof Iterator` | `true` | `false` |
| `AIP.next.call(new Map().keys())`, `…call({})` (and per kind) | `Method Array Iterator.prototype.next called on incompatible receiver …` (`%RegExpStringIterator%` for that kind) | absent |
| a member added to `%ArrayIteratorPrototype%`, or a replaced `next` | seen by every iterator of that kind | not seen |
| `Object.create(Iterator.prototype)[Symbol.iterator]()`, `%GeneratorPrototype%[Symbol.iterator]()`, an Iterator helper (`.map`, `.toArray`) on an ordinary object inheriting `Iterator.prototype` | `this`; the helper | a stack overflow that aborted the process |
| `Object.create(Array.prototype).zz` after `Array.prototype.zz = 1` (any member a script put on an intrinsic prototype kept as a namespace, read through an explicit chain) | `1` | `undefined`: the chain walk skipped namespace handles |

### Still open — found here, not fixed

| Case | node | node-js |
|---|---|---|
| `class C extends Iterator {}` | the abstract `Iterator` constructor (callable via `super`) | `Iterator is not a constructor` |
| `for (k in Object.create(Iterator.prototype))` after `Iterator.prototype.q = 1` | `q` | nothing: `enum_keys` does not list a namespace prototype's patched members |
| the `URLSearchParams`, `Headers` and `FormData` iterators' prototype | its own `next` + tag (plus `inspect.custom` for URLSearchParams), inheriting `Iterator.prototype` | `Iterator.prototype`'s member list itself |

## FIXED in round 24 — the Buffer pool, verified against node v26.12.1

Pinned in `examples/bufferpool.js`; each part was re-broken alone and the
record went red.

| Case | node | was |
|---|---|---|
| `Buffer.from('abc').byteOffset`, `.buffer.byteLength`, then the next small Buffer's | `0`, `65600`, `8` — slices of one 64 KiB pool (plus 64 bytes of alignment padding), 8-byte aligned | `0`, `3`, `0` — every Buffer owned an exactly-sized buffer |
| which allocators pool | `Buffer.from` of a string / array-like / `{type:'Buffer',data}`, `allocUnsafe`, `concat`, `copyBytesFrom`, `fs.readFileSync`, `zlib.*Sync` and async results; not `alloc`, `allocUnsafeSlow`, `of`, or anything at or above `Buffer.poolSize >>> 1` | none |
| a string near the pool's end | a new pool when the estimate (4 bytes per UTF-16 unit, or the real length once that reaches the limit) does not fit | — |
| `Buffer.from('a').buffer.transfer()`, `structuredClone(pool, { transfer: [pool] })` | `TypeError: ArrayBuffer is not detachable and could not be cloned.`; `DataCloneError: Cannot transfer object of unsupported type.` | the pool was detached |
| `Buffer.from({ type: 'Buffer', data: [1, 2] })` | `<Buffer 01 02>` | `ERR_INVALID_ARG_TYPE` |
| `isDeepStrictEqual(Buffer.from('abc'), Buffer.alloc(3, 'abc'))` | `true` (compared by the bytes viewed) | `false` once the two sat at different offsets: `assert` compared `byteOffset` and the whole shared store |

### Still open — found here, not fixed

| Case | node | node-js |
|---|---|---|
| `assert.deepEqual(Buffer.from('abc'), new Uint8Array([97, 98, 99]))` (loose) | passes | fails: a Buffer and a typed array are compared through different internal slots |

## FIXED in round 25 — `console.dir` and `formatWithOptions` options, timer clamping, `AbortSignal.any`, ICU 79 date patterns and zone names, verified against node v26.12.1

Pinned in `tests/language_parity.rs` (`console_dir_spreads_its_options_over_custom_inspect_false`,
`format_with_options_applies_the_bag_to_every_inspect`,
`locale_date_patterns_follow_icu_79`, `abort_signal_any_follows_its_sources`,
`zone_names_come_from_the_metazone`), `tests/timers.rs`
(`out_of_range_timeouts_clamp_to_one_millisecond`) and `parity-scripts/data/28_date_locale_options.js`.

| Case | node | was |
|---|---|---|
| `console.dir({a:{b:{c:{d:1}}}}, {depth: 0})` | `{ a: [Object] }` — the options bag reaches `inspect` | `{ a: { b: { c: [Object] } } }` — options ignored |
| `console.dir(obj)` where `obj` has `[util.inspect.custom]` | the raw object: `console.dir` is `inspect(obj, { customInspect: false, ...options })` | the custom method's output |
| `util.formatWithOptions({depth: 0}, "%O", {a:{b:1}})` | `{ a: [Object] }` | `{ a: { b: 1 } }` — the bag was dropped |
| `setTimeout(b, 1); setTimeout(c, 0)` | `b` then `c` — the `Timeout` constructor clamps every duration outside `[1, 2**31-1]` to 1, with `TimeoutNegativeWarning` / `TimeoutNaNWarning` (once each) and `TimeoutOverflowWarning` | `c` first: 0 was a shorter delay than 1; an overflow was not clamped (`3e9` waited ~35 days); no warnings |
| `AbortSignal.any([a.signal, b.signal])` | a composite signal that aborts with the first source; a timeout signal does not hold the process open (`setUnrefTimeout`) | `AbortSignal.any is not a function`; `AbortSignal.timeout(50).onabort` kept the process alive and fired |
| `{weekday: 'short', year: 'numeric', second: 'numeric'}` | `Fri, 2024, 9` — CLDR 49's `Day-Of-Week` append item is `{1}, {0}` | `2024 Fri, 9` (CLDR 47's `{0} {1}`) |
| `{year: '2-digit', month: 'short'}` | `Feb ’24` — CLDR 49's `yyMMM` / `yyMMMd` / `yy` items, which only a two-digit-year request may match (ICU 79 `yearLengthIsCompatible`) | `Feb 24` |
| `String(new Date(0))` under `TZ=Europe/Paris`; `timeZoneName: 'long'` in `Asia/Kolkata` | `GMT+0100 (Central European Standard Time)`; `India Standard Time` — ICU names a zone through its metazone (`src/tznames.rs`, a transcription of ICU 79.1's zone aliases, metazone history and en names): `toString` by the metazone the zone belongs to now, daylight per V8's equivalent-time rule, else the zone's current raw offset; `timeZoneName` by the metazone at the instant, from 1970 on | `(CET)` — the `localtime` abbreviation; `GMT+05:30` — only UTC, GMT and the US zones had names. Over every zone `Intl.supportedValuesOf('timeZone')` lists, `toString` at four sample instants and the `long`/`short` names match node except for `America/Punta_Arenas` (below) |

### Still open — found here, not fixed

| Case | node v26.12.1 | node-js |
|---|---|---|
| `Europe/London`, `timeZoneName: 'shortGeneric'` / `'longGeneric'` | `United Kingdom Time` / `British Time` — CLDR 49's `British` metazone and the location format | `GMT` / `Greenwich Mean Time`: GENERIC names are still keyed by the `localtime` abbreviation (US zones, GMT, UTC only) |
| `America/Punta_Arenas` in 2024 under `TZ` | `Chile Summer Time` | `Chile Standard Time` — its TZif type is not daylight time; ICU's rules say it is |
| `Object.getOwnPropertyNames(Date.prototype).length` | `48` (`toTemporalInstant`) | `47` — `Temporal` is not implemented (`examples/protolistings.js`) |
| `util.inspect('x', {colors: true})` | `\x1b[32m'x'\x1b[39m` | `'x'` — the inspector has no stylize pass |
| `Readable.from(['ab']).pipe(new PassThrough()).on('data', …)`; `pipe` into a `Writable`; `push` after `pipe` | `ab`; `finish`; the pushed chunk | nothing; no `finish`; nothing — `src/stdlib/stream.rs` is a best-effort native model (no flowing/paused modes, `pipe` copies the queue once). The fix is a port of `lib/internal/streams` like `webstreams.js` |
| `const s = 1; (0, eval)('typeof module')` | `undefined` — global code does not see the entry module's scope | `object`: the entry script's top-level bindings live in the global scope |
| `{ using x = { [Symbol.dispose]() {} } }`, `DisposableStack`, `SuppressedError` | supported | `SyntaxError`; `undefined` |

## FIXED in round 26 — verified against node v26.12.1

Each row is pinned by a test in `tests/` that fails without the fix.

| Case | node | was |
|---|---|---|
| `pop`, `shift`, `unshift`, `sort`, `reverse`, `fill`, `splice`, `copyWithin`, `push()` on a frozen, sealed or fixed-`length` array (`array_mutators_refuse_a_frozen_or_sealed_array_as_the_spec_steps_do`) | the TypeError of the first refused `Set`/`DeletePropertyOrThrow` of the spec steps (`Cannot delete property '2' of [object Array]`, `Cannot assign to read only property '0' …`), the array left as that step found it | every mutator but `push(x)` edited the element vector and returned normally |
| `a[5] = 1` past a non-writable `length`; strict `sealed.length = 1` | refused (`Cannot assign to read only property 'length'`); `Cannot delete property '2'` | the array grew; the shrink stopped silently |
| `eval("x; const x = 1")`, `(0, eval)("typeof y; let y")`, `vm.runInThisContext("m; let m = 1")` (`eval_code_has_a_dead_zone_at_its_top_level`) | `ReferenceError: Cannot access 'x' before initialization` | `x is not defined`; `typeof` answered `"undefined"` — eval code hoisted no dead zone |
| `(0, eval)("let q = 1"); typeof q` | `undefined` — an indirect eval's lexical declarations get their own environment | `number`: they became globals |
| `parentPort.close()` in a worker; `process.exit(3)` in a worker; `process.exitCode = 4` in a worker (`a_worker_ends_on_port_close_and_on_its_own_process_exit`) | the port emits `'close'` and the worker ends; the worker ends and its `Worker` emits `'exit'` with 3; `'exit'` with 4 | the worker never ended; the whole process exited with 3, no `'exit'` event; `'exit'` with 0 |
| `new Blob(['ab', 'cd']).stream()` (`blob_stream_yields_one_chunk_per_part`) | a byte `ReadableStream` yielding `ab`, `cd` — one chunk per part (`createBlobReaderStream`, `blob_stream.js`) | `TypeError: Response.body streaming is not implemented on this build` |
| `clearTimeout(setImmediate(f))`, `clearImmediate(setTimeout(f, 1))`, `clearTimeout(id)` of a timer never coerced to `id` (`each_clear_function_clears_only_its_own_kind`) | no effect — each clears only its own kind, and an id only once the `Timeout` has coerced to it | the timer was cancelled |
| `tls.rootCertificates`, `tls.DEFAULT_MIN_VERSION`/`DEFAULT_MAX_VERSION`/`DEFAULT_CIPHERS`/`DEFAULT_ECDH_CURVE`/`CLIENT_RENEG_*`, `tls.getCACertificates()` (`tls_root_certificates_are_nodes_bundled_store`) | node's bundled PEMs (frozen; `src/stdlib/root_certs.pem` from `scripts/gen_root_certs.pl`); `'TLSv1.2'`, `'TLSv1.3'`, …; the bundled store | `undefined`; `[]` |

## FIXED in round 27 — class heritage and `events.once`, verified against node v26.14.0

Pinned by `parity-scripts/lang/48_class_heritage_link.js`,
`parity-scripts/lang/49_class_extends_validation.js`,
`parity-scripts/objects/39_instanceof_proxy_ctor.js` and
`parity-scripts/async/34_events_once.js`.

| Case | node | was |
|---|---|---|
| `Object.setPrototypeOf(B, O)` on `class B extends A` | `getPrototypeOf(B) === O`; statics, static `super.x` and `super()` resolve through `O` (GetSuperConstructor reads the live `[[Prototype]]`) | the `extends` value frozen at definition answered all four |
| `Object.setPrototypeOf(B.prototype, X)`, then `super.m()` in an instance method | `X.m` | `A.prototype.m` |
| `super()` reaching a non-constructor (`extends null`, a re-parented class) | `TypeError: Super constructor null of B is not a constructor` (`#<Object>` for an object, `anonymous class` for a nameless class) | `super is not a constructor`, or — for a re-parented class — the old parent ran |
| `class N extends null {}` | `getPrototypeOf(N) === Function.prototype`; `getPrototypeOf(N.prototype)` is `null` | `null`; `[Object: null prototype] {}` |
| `class extends 1 {}`, `extends {}`, `extends (() => 1)`, `extends Math.max`, … | `TypeError: Class extends value 1 is not a constructor or null` | the class was built |
| `class extends f.bind(null) {}`; `extends F` with `F.prototype = 3` | `TypeError: Class extends value does not have valid prototype property undefined` / `3` | the class was built |
| `class K extends new Proxy(F, h)` | the `prototype` trap runs once | twice |
| `x instanceof new Proxy(F, {})` | `F.prototype` (read through the trap) found on `x`'s chain | always `false` |
| `Reflect.construct`/`extends` on a module class (`http.Server`, `net.Socket`) | a constructor | `TypeError: … is not a constructor` — `IsConstructor` refused every namespaced builtin |
| `events.once(e, "go")`, then `e.emit("error", err)` (`parity-scripts/async/34_events_once.js`) | the promise rejects with `err` — `once` installs an `error` listener | `emit` threw `err` uncaught: the promise was parked in a hidden waiter map, so no listener existed |
| `once(e, "x", { signal })`, `once(e, "x", 5)`, `once(eventTarget, "ping")`, `e.listenerCount("go")` while waiting | AbortError on abort (or up front); `ERR_INVALID_ARG_TYPE`; resolves `[Event]`; `1` (plus `1` on `error`) | options ignored; no EventTarget support; `0` |
| `once(e, "z").then(f); e.emit("z")` against a microtask chain | `f` runs third — `once` is an async function returning a promise (port of node's `lib/events.js`) | first |

Remaining: a native constructor's `prototype` is not modelled for every module
class — `http.Server.prototype` reads `undefined` — so the
`valid prototype property` check is applied only to script-made parents
(function, class, bound function, proxy), and `Reflect.construct(http.Server, [])
instanceof http.Server` is `false` where node says `true`.
`events.once` omits node's `kResistStopPropagation` listener flag: this
EventTarget has no such option, so an `abort` listener installed by `once` on a
signal is skipped by a `stopImmediatePropagation()` call made before it.

## FIXED in round 28 — node's stream library and what is built on it, verified against node v26.15.1

`stream`, `stream/promises`, `stream/consumers`, `zlib`, the `fs` file streams,
`crypto`'s `Hash`/`Hmac`/`Cipheriv`/`Decipheriv` and `http.IncomingMessage` are
node's own JavaScript over native handles. Each row is pinned by a case under
`parity-scripts/`.

| Case | node | was |
|---|---|---|
| `Readable.from(x).pipe(dest)`, backpressure, `finish`/`close` order, `compose`, the `map`/`filter`/`toArray` operators (`stdlib/35`, `50`, `53`) | `lib/internal/streams` | a native approximation: a second `pipe`, a late `push` and `finish` were lost |
| `zlib` streams, trailing data, `flush`, `params`, dictionaries, Brotli and zstd (`stdlib/54`–`56`) | output as input arrives | one-shot codecs run at the end |
| `fs.createReadStream` / `createWriteStream` (`stdlib/57`) | `Readable` / `Writable` subclasses | inert objects that `pipeline` refused |
| `pipeline(file, createHash('sha256'))`, `cipher.update()` (`stdlib/58`) | a digest; each block as it completes | `ERR_MISSING_ARGS`; nothing until `final()` |
| `aes-256-gcm`, `chacha20-poly1305`, `setAAD`, `getAuthTag`, `sha384`, `sha3-256`, `blake2b512`, … (`stdlib/58`) | supported | `Unknown cipher`, `Digest method not supported` |
| `for await (const c of req)`, `req.pipe(res)`, `req.on('data')` after an `await` (`stdlib/61`) | the body | two TypeErrors; the body was lost |
| a chunked request body, repeated `Cookie` headers, `setHeader('Set-Cookie', [a, b])`, `req.socket.remoteAddress` (`stdlib/61`) | decoded; joined with `; `; two lines; the peer | never delivered; the last one; `a,b`; `undefined` |
| `get x() { Object.defineProperty(this, 'x', { value }) }` (`lang/53`) | the value from then on | the getter ran on every read |
| a file's `const process = …`, `class URL {}` at top level (`lang/32`, `50`) | the module's own binding | replaced the global |
| `static name = 1`, a static field over an inherited setter (`lang/51`, `52`) | defined | assigned: refused, or the setter ran |
| `fs.statSync(p, { throwIfNoEntry: false })`, `for await (const e of dir)` (`stdlib/59`, `60`) | `undefined`; the entries | `ENOENT` thrown; not iterable |
| `util.inspect` of a URL, Headers, Event, Blob or function with accessors (`stdlib/31`, `34`, `49`, `51`) | node's own inspect hooks | an approximation |
| `fetch(u, { body: new URLSearchParams() })` (`stdlib/52`) | sends its `Content-Type` | no header |

### Still open — found in round 28, not fixed

| Case | node v26.15.1 | node-js |
|---|---|---|
| `events.on` and web-stream iterator results; the listener `'removeListener'` gets for a once-wrapper; the message of an async `readFile` of a directory | `{ value, done }`; the wrapped function; no path | the answers of the node that recorded `tests/data/parity_expected.txt`: `{ done, value }`; the wrapper; the path |
| `spawn('cat').stdin.write('a')`, output before the child exits | live pipes | `child.stdin` is `undefined`; the child has already run to completion |
| `res.write()` before `res.end()`; `net.Socket` in `pipeline` | sent as written; a Duplex | buffered until `end()`; a native emitter |
| `fs.watch(dir)` | an FSWatcher | `fs.watch is not a function` |
| `fs.globSync(p, { cwd, exclude })`, `{a,b}`, `[ab]` | minimatch | `*`, `?` and `**` only, always from the working directory |
| `crypto.subtle.importKey`, `encrypt`, `sign`, `deriveBits`, … | supported | `is not a function`; only `digest` exists |

## FIXED in round 29 — classes, private names, exotic instances, verified against node v26.15.1

Pinned in `tests/cases/` (a program beside the stdout node printed for it),
replayed by `tests/reference_cases.rs`.

| Case | node | was |
|---|---|---|
| `const mk = B => class X extends B { hi() { return 'X' + super.hi() } }`, `new (mk(mk(Base)))().hi()`; two classes of one name | `super` starts from the method's own home object | resolved by class NAME: `Maximum call stack size exceeded`; the other class's method |
| `class A { #x = 1; a() { return this.#x } } class B extends A { #x = 2; b() { return this.#x } }` | two private names, `1 2` | one slot keyed by spelling, `2 2`; two classes from one factory passed each other's brand checks |
| private fields on a `Map`, `Error`, `Array`, `Promise`, function or frozen instance | work | `Cannot read private member … from an object whose class did not declare it` |
| `{ '#a': 1 }` | `{ '#a': 1 }` | `{}`: every key starting with `#` was hidden |
| `super.m?.()`, `super.x` in a field initializer | called on `this` | `Cannot read properties of undefined` |
| `m = new Map; m.f = () => 3; m.f()`; `m.get = …` | the own property | `m.f is not a function`; the override was ignored |
| a base constructor returning a Proxy or Promise | becomes `this`; fields are defined on it | ignored |
| `u = new Uint8Array(2); u.length = 5` | ignored (strict: a TypeError, as for `Map.prototype.size`) | `u` became five elements long |
| `u.foo = 'x'; Object.keys(u)`, `console.log(u)` on a typed array or Buffer | `[ '0', '1', 'foo' ]`, `Uint8Array(2) [ 0, 0, foo: 'x' ]` | the property was listed nowhere |
| `console.log` of a Date, RegExp, boxed primitive, `WeakMap` or `ArrayBuffer` subclass, and of own properties on a Promise, `WeakMap` or `ArrayBuffer` | `D 1970-…`, `R /a/`, `[String (St): 'ab']`, `W [WeakMap] { … }` | the base class name; the properties were dropped |
| `for (const x;;) {}`, `for (let a, b of [])`, `class A { constructor() { super() } }`, `class A { get constructor() {} }`, `try {}`, `[...a, b] = c`, a newline before `=>` | `SyntaxError` | accepted; the first looped forever |
| `const { ...r } = null`, `(({ ...r }) => {})()`, a `for`/`catch` head destructuring `undefined` | `Cannot destructure 'null' as it is null.` | bound an empty object |
| `/(?<a>x)\|(?<a>y)/.exec('y').groups.a` | `y` | `undefined` |
| `/(b)/.test('abc'); RegExp.$1`, `RegExp.lastMatch`, `` RegExp['$`'] `` | `b`, `b`, `a` | `undefined` |
| a RegExp subclass or instance with its own `exec`, used by `replace`, `match`, `matchAll`, `search` | the override runs | ignored |
| `'a'.replace('a', () => ({ toString: () => 'x' }))` | `x` | `[object Object]` |
| `[].map(5)`, `[1].reduce(5)`, `new Uint8Array(0).forEach(5)` | `TypeError: number 5 is not a function` | returned |
| `[1].map(2)`; `Object.freeze([1]).push(2)`; `String.raw()`; `new WeakRef(1)` | `number 2 is not a function`; `Cannot add property 1, object is not extensible`; TypeErrors | other wordings, or no error |
| `fs.mkdirSync('a/b/c', { recursive: true })` | the first directory created | `undefined` |
| `fs.rmSync(dir)` without `recursive`; `fs.cpSync(dir, d)` | `ERR_FS_EISDIR` | an empty directory was removed; a plain `EISDIR` |
| `fs.readFileSync(f, 'bogus')`, `fs.writeFileSync(f, 5)`, `fs.readFile(f)` | `ERR_INVALID_ARG_VALUE`; `ERR_INVALID_ARG_TYPE` twice | decoded as UTF-8; wrote `5`; ignored |

### Still open — found in round 29, not fixed

| Case | node v26.15.1 | node-js |
|---|---|---|
| `fs.rmSync(dir)` | a `SystemError` with `info`, `errno`, `syscall`, `path` | an `Error` with the same `code` and message |
| `for (let in {})`, `for (let let of [])`, sloppy `for (var i = 0 in {})` | accepted; SyntaxError; accepted | SyntaxError; accepted; SyntaxError |
| `[a, ...b,] = []`, a bare `enum` | `SyntaxError` | accepted |
| `/^.$/.test('\u{1F600}')`; `/\p{RGI_Emoji}/v` | `false`; supported | `true`; `SyntaxError` |
| `class F extends Function {}`; `console.log(new F)` | `[Function: anonymous] F` | `[Function: anonymous]` |
| `Object.getPrototypeOf(Object.getPrototypeOf(function* () {})) === Function.prototype` | `true` | `false` |
| `new ArrayBuffer(8, { maxByteLength: 16 })` under a length-tracking view, and in `console.log` | tracks `resize`; no `maxByteLength` line | fixed length; printed |
| `node -e 'const s = 1; console.log(new Function("return s")())'` | `1` | `ReferenceError: Cannot access 's' before initialization` |
