//! Node's own JavaScript library, run as node runs it.
//!
//! `stream`, `stream/promises`, `stream/consumers`, `zlib` and the file
//! streams are ordinary JavaScript in node, and their observable behaviour —
//! which tick `finish` lands on, when `drain` fires, how an error crosses a
//! `pipeline` — IS that code. The files under `nodelib/` are node's, embedded;
//! `nodelib/bootstrap.js` supplies `primordials`, `internalBinding` and the
//! `internal/*` modules they import. Each file is compiled on its first
//! `require`, so a program that uses no stream pays nothing.

use crate::host::{invoke, with_host, JsObj};
use fusevm::Value;
use indexmap::IndexMap;
use std::cell::RefCell;

/// The embedded files, by the id node requires them under.
const FILES: &[(&str, &str)] = &[
    (
        "internal/crypto/cipher",
        include_str!("nodelib/internal/crypto/cipher.js"),
    ),
    (
        "internal/crypto/hash",
        include_str!("nodelib/internal/crypto/hash.js"),
    ),
    (
        "internal/events/abort_listener",
        include_str!("nodelib/internal/events/abort_listener.js"),
    ),
    (
        "internal/fixed_queue",
        include_str!("nodelib/internal/fixed_queue.js"),
    ),
    (
        "internal/fs/streams",
        include_str!("nodelib/internal/fs/streams.js"),
    ),
    (
        "internal/http/incoming",
        include_str!("nodelib/internal/http/incoming.js"),
    ),
    (
        "internal/http/message",
        include_str!("nodelib/internal/http/message.js"),
    ),
    (
        "internal/streams/add-abort-signal",
        include_str!("nodelib/internal/streams/add-abort-signal.js"),
    ),
    (
        "internal/streams/compose",
        include_str!("nodelib/internal/streams/compose.js"),
    ),
    (
        "internal/streams/destroy",
        include_str!("nodelib/internal/streams/destroy.js"),
    ),
    (
        "internal/streams/duplex",
        include_str!("nodelib/internal/streams/duplex.js"),
    ),
    (
        "internal/streams/duplexify",
        include_str!("nodelib/internal/streams/duplexify.js"),
    ),
    (
        "internal/streams/duplexpair",
        include_str!("nodelib/internal/streams/duplexpair.js"),
    ),
    (
        "internal/streams/end-of-stream",
        include_str!("nodelib/internal/streams/end-of-stream.js"),
    ),
    (
        "internal/streams/from",
        include_str!("nodelib/internal/streams/from.js"),
    ),
    (
        "internal/streams/iter/types",
        include_str!("nodelib/internal/streams/iter/types.js"),
    ),
    (
        "internal/streams/lazy_transform",
        include_str!("nodelib/internal/streams/lazy_transform.js"),
    ),
    (
        "internal/streams/legacy",
        include_str!("nodelib/internal/streams/legacy.js"),
    ),
    (
        "internal/streams/operators",
        include_str!("nodelib/internal/streams/operators.js"),
    ),
    (
        "internal/streams/passthrough",
        include_str!("nodelib/internal/streams/passthrough.js"),
    ),
    (
        "internal/streams/pipeline",
        include_str!("nodelib/internal/streams/pipeline.js"),
    ),
    (
        "internal/streams/readable",
        include_str!("nodelib/internal/streams/readable.js"),
    ),
    (
        "internal/streams/state",
        include_str!("nodelib/internal/streams/state.js"),
    ),
    (
        "internal/streams/transform",
        include_str!("nodelib/internal/streams/transform.js"),
    ),
    (
        "internal/streams/utils",
        include_str!("nodelib/internal/streams/utils.js"),
    ),
    (
        "internal/streams/writable",
        include_str!("nodelib/internal/streams/writable.js"),
    ),
    (
        "internal/validators",
        include_str!("nodelib/internal/validators.js"),
    ),
    (
        "internal/webstreams/adapters",
        include_str!("nodelib/internal/webstreams/adapters.js"),
    ),
    ("stream", include_str!("nodelib/stream.js")),
    (
        "stream/consumers",
        include_str!("nodelib/stream/consumers.js"),
    ),
    (
        "stream/promises",
        include_str!("nodelib/stream/promises.js"),
    ),
    (
        "internal_binding/crypto",
        include_str!("nodelib/internal_binding/crypto.js"),
    ),
    (
        "internal_binding/zlib",
        include_str!("nodelib/internal_binding/zlib.js"),
    ),
    ("zlib", include_str!("nodelib/zlib.js")),
];

/// The public core modules served from here: `require(id)` is the file's
/// `module.exports`, not a native namespace.
const PUBLIC: &[&str] = &["stream", "stream/consumers", "stream/promises", "zlib"];

/// The native bindings `internalBinding` finds here, each a namespace.
const BINDINGS: &[&str] = &["crypto_handle", "event_loop", "zlib_codec"];

/// Members of the `event_loop` binding.
pub const EVENT_LOOP: &[&str] = &["queueIo"];

thread_local! {
    static REQUIRE: RefCell<Option<Value>> = const { RefCell::new(None) };
}

/// Whether `require(id)` is answered by an embedded file.
pub fn is_public(id: &str) -> bool {
    PUBLIC.contains(&id)
}

/// `require(id)` inside node's library: an embedded file, a bootstrap module
/// or a native core module.
pub fn require(id: &str) -> Result<Value, String> {
    let loader = match REQUIRE.with(|r| r.borrow().clone()) {
        Some(f) => f,
        None => {
            let factory = crate::eval_internal_cached(include_str!("nodelib/bootstrap.js"))?;
            let args = with_host(|h| {
                let global = h.global_object();
                let mut args = vec![global];
                for hook in [
                    "@@compile",
                    "util.@@nodeError",
                    "@@require",
                    "@@webInternal",
                ] {
                    let name = match hook.strip_prefix("@@") {
                        Some(_) => format!("nodelib.{hook}"),
                        None => hook.to_string(),
                    };
                    args.push(h.alloc(JsObj::Builtin(name)));
                }
                let bindings = BINDINGS
                    .iter()
                    .map(|b| (b.to_string(), h.alloc(JsObj::Builtin(b.to_string()))))
                    .collect::<IndexMap<_, _>>();
                let mut bindings = bindings;
                bindings.insert(
                    "file_handle".into(),
                    h.alloc(JsObj::Builtin("nodelib.@@fileHandle".into())),
                );
                args.push(h.new_object(bindings));
                args
            });
            let f = invoke(&factory, args, None)?;
            REQUIRE.with(|r| *r.borrow_mut() = Some(f.clone()));
            f
        }
    };
    let id = with_host(|h| h.new_str(id));
    invoke(&loader, vec![id], None)
}

/// Node's `[util.inspect.custom]` method for native instances of `tag`
/// (`inspect_hooks.js`), or `undefined`.
pub fn inspect_hook(tag: &str) -> Result<Value, String> {
    thread_local! {
        static HOOKS: RefCell<Option<Value>> = const { RefCell::new(None) };
    }
    let hooks = match HOOKS.with(|h| h.borrow().clone()) {
        Some(v) => v,
        None => {
            let factory = crate::eval_internal(include_str!("inspect_hooks.js"))?;
            let args = with_host(|h| {
                let global = h.global_object();
                let mut args = vec![global];
                for f in [
                    "util.inspect",
                    "util.formatWithOptions",
                    "nodelib.@@headersEntries",
                ] {
                    args.push(h.alloc(JsObj::Builtin(f.into())));
                }
                args
            });
            let v = invoke(&factory, args, None)?;
            HOOKS.with(|h| *h.borrow_mut() = Some(v.clone()));
            v
        }
    };
    crate::builtins::get_property(&hooks, tag)
}

/// A member of an embedded module.
pub fn member(id: &str, name: &str) -> Result<Value, String> {
    crate::builtins::get_property(&require(id)?, name)
}

/// The host hooks `bootstrap.js` is handed.
pub const METHODS: &[&str] = &[
    "@@compile",
    "@@fileHandle",
    "@@headersEntries",
    "@@require",
    "@@webInternal",
];

pub fn call(method: &str, args: &[Value]) -> Option<Result<Value, String>> {
    let id = super::arg_str(args, 0);
    Some(match method {
        "@@compile" => compile(&id),
        "@@fileHandle" => super::fs_promises::file_handle_module(),
        "@@require" => crate::module::require(&id, std::path::Path::new("/"), ""),
        "@@headersEntries" => Ok(super::fetch::headers_entries_object(
            args.first().unwrap_or(&Value::Undef),
        )),
        "@@webInternal" => super::stream_web::internal_module(&id),
        _ => return None,
    })
}

pub fn event_loop_call(method: &str, args: &[Value]) -> Option<Result<Value, String>> {
    match method {
        // Deliver as a finished thread-pool request: in the poll phase, with a
        // microtask checkpoint after it.
        "queueIo" => {
            let cb = args.first().cloned()?;
            with_host(|h| h.queue_io_callback(cb, Vec::new()));
            Some(Ok(Value::Undef))
        }
        _ => None,
    }
}

/// The file `id` in node's builtin wrapper (`BuiltinLoader::LookupAndCompile`'s
/// parameter list), or `undefined`.
fn compile(id: &str) -> Result<Value, String> {
    let Some((_, src)) = FILES.iter().find(|(name, _)| *name == id) else {
        return Ok(Value::Undef);
    };
    crate::eval_internal_cached(&format!(
        "(function (exports, require, module, process, internalBinding, primordials) {{{src}\n}})"
    ))
}
