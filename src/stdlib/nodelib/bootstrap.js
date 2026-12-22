// The loader and the internals under node's own library files in this
// directory. Every other `.js` file here is node v26.15.1's `lib/` file of the
// same path (node is MIT-licensed), embedded and evaluated through
// `src/stdlib/nodelib.rs`. They are node's text except where this runtime has
// no counterpart, which is only:
//
// * `readable.js`, `writable.js`, `duplex.js`: the constructor's
//   `this._events ??= {…}` shape hint is dropped. Listener lists belong to the
//   native `EventEmitter`, which has no `_events` object.
// * `readable.js`: `FastBuffer` comes from `internal/buffer`, as in `zlib.js`,
//   rather than off `Buffer[Symbol.species]`.
//
// This file is a function of the host's hooks returning
// `requireBuiltin(id)`:
//
// * `global`       — the global object. Every intrinsic and global below is
//   read off it, never as a bare name: an entry script's top-level
//   `const process = …` would otherwise shadow (or, still in its dead zone,
//   throw for) the library's own reference.
// * `compile(id)`  — the file `id` wrapped as node wraps a builtin, or
//   `undefined` when it is not embedded.
// * `nodeError`    — `util.@@nodeError`, node's coded errors.
// * `publicRequire`— this runtime's native core modules.
// * `webInternal`  — an `internal/webstreams/*` module of the web-streams port.
// * `bindings`     — native bindings by name (`crypto_handle`, `zlib_codec`, …).
(function (global, compile, nodeError, publicRequire, webInternal, bindings) {
'use strict';

const {
  AbortController, AbortSignal, AggregateError, Array, ArrayBuffer, Blob,
  Error, Event, Function, JSON, Map, Number, Object, Promise, Proxy,
  RangeError, Reflect, RegExp, Set, String, Symbol, SyntaxError, TextDecoder,
  TextEncoder, TypeError, URIError, Uint8Array, process, queueMicrotask,
} = global;

// ── primordials ─────────────────────────────────────────────────────────────
//
// node's `per_context/primordials.js` names each intrinsic `<Owner><Member>`
// (`ArrayPrototypePush`, `TypedArrayPrototypeGetLength`, `SymbolIterator`).
// Built eagerly that is a reflective walk over every global; here a name is
// resolved from its parts the first time a file destructures it.

const { bind, call } = Function.prototype;
const uncurryThis = bind.bind(call);
const TypedArray = Object.getPrototypeOf(Uint8Array.prototype).constructor === Object ?
  Uint8Array : Object.getPrototypeOf(Uint8Array.prototype).constructor;

const special = {
  __proto__: null,
  uncurryThis,
  AsyncIteratorPrototype: Object.getPrototypeOf(
    Object.getPrototypeOf(async function* () {}).prototype),
  FunctionPrototypeSymbolHasInstance: (fn, value) =>
    Function.prototype[Symbol.hasInstance].call(fn, value),
  RegExpPrototypeSymbolReplace: (re, str, value) => re[Symbol.replace](str, value),
  SafeMap: Map,
  SafeSet: Set,
  SafePromiseAll: (promises, mapFn) => Promise.all(mapFn ? promises.map(mapFn) : promises),
  SafePromiseAllReturnVoid: async (promises, mapFn) => {
    await Promise.all(mapFn ? promises.map(mapFn) : promises);
  },
  SafePromisePrototypeFinally: (promise, fn) => promise.finally(fn),
  TypedArrayPrototypeGetBuffer: (view) => view.buffer,
  TypedArrayPrototypeGetByteLength: (view) => view.byteLength,
  TypedArrayPrototypeGetByteOffset: (view) => view.byteOffset,
  TypedArrayPrototypeGetLength: (view) => view.length,
  TypedArrayPrototypeSet: uncurryThis(Uint8Array.prototype.set),
  TypedArrayPrototypeSubarray: uncurryThis(Uint8Array.prototype.subarray),
  TypedArrayPrototypeFill: uncurryThis(Uint8Array.prototype.fill),
  TypedArrayPrototypeIncludes: uncurryThis(Uint8Array.prototype.includes),
};

const lower = (s) => s[0].toLowerCase() + s.slice(1);

function resolvePrimordial(name) {
  if (name in special) return special[name];
  if (Object.hasOwn(global, name) || global[name] !== undefined) return global[name];
  const proto = /^([A-Z]\w*?)Prototype([A-Z]\w*)$/.exec(name);
  // `ObjectSetPrototypeOf` has the shape too, but no global `ObjectSet`.
  if (proto && global[proto[1]] !== undefined) {
    const owner = global[proto[1]].prototype;
    const method = owner[lower(proto[2])];
    if (typeof method === 'function') return uncurryThis(method);
  }
  // `SymbolIterator`, `ObjectKeys`, `ArrayIsArray`, `JSONParse`, `MathMax`.
  const owned = /^(Array|ArrayBuffer|BigInt|Date|Error|JSON|Math|Number|Object|Promise|Proxy|Reflect|String|Symbol)([A-Z]\w*)$/.exec(name);
  if (owned) {
    const owner = global[owned[1]];
    const member = [lower(owned[2]), owned[2]].find((k) => owner[k] !== undefined);
    if (member !== undefined) {
      const value = owner[member];
      // node binds `Promise`'s statics to it; the others ignore `this`.
      return owned[1] === 'Promise' ? value.bind(owner) : value;
    }
  }
  throw new Error(`primordials.${name} is not available`);
}

const primordials = new Proxy({ __proto__: null }, {
  get(cache, name) {
    return name in cache ? cache[name] : (cache[name] = resolvePrimordial(name));
  },
});

// ── the module table ────────────────────────────────────────────────────────

const builtins = { __proto__: null };
const loaded = { __proto__: null };

function requireBuiltin(id) {
  const cached = loaded[id];
  if (cached !== undefined) return cached.exports;
  const module = { exports: {} };
  const make = builtins[id];
  if (make !== undefined) {
    loaded[id] = module;
    module.exports = make();
    return module.exports;
  }
  if (id.startsWith('internal/webstreams/') && id !== 'internal/webstreams/adapters') {
    return webInternal(id);
  }
  const body = compile(id);
  if (body === undefined) return publicRequire(id);
  loaded[id] = module;
  try {
    Reflect.apply(body, undefined,
                  [module.exports, requireBuiltin, module, process, internalBinding, primordials]);
  } catch (err) {
    delete loaded[id];
    throw err;
  }
  return module.exports;
}

// `internalBinding(name)`: node's C++ side. `constants` groups by subsystem what
// the public modules expose; the handles come from the host.
const bindingLoaders = {
  __proto__: null,
  crypto: () => requireBuiltin('internal_binding/crypto'),
  zlib: () => requireBuiltin('internal_binding/zlib'),
  // Only `windowsHandle` reaches it, which `isWindows` refuses first.
  fs: () => ({ __proto__: null }),
  constants() {
    const os = publicRequire('os').constants;
    return {
      __proto__: null,
      os,
      fs: publicRequire('fs').constants,
      zlib: internalBinding('zlib').constants,
    };
  },
};
const loadedBindings = { __proto__: null };

function internalBinding(name) {
  if (name in loadedBindings) return loadedBindings[name];
  const binding = bindings[name] ?? bindingLoaders[name]?.();
  if (binding === undefined) throw new Error(`No such binding: ${name}`);
  return loadedBindings[name] = binding;
}

// ── internal/errors ─────────────────────────────────────────────────────────

// The error a `nodeError` call throws, returned instead: node constructs these
// with `new` and throws, emits or calls back with them.
function made(kind, ...args) {
  try {
    nodeError(kind, ...args);
  } catch (err) {
    return err;
  }
}

const codes = { __proto__: null };

// node's `E(code, message, Base, ...others)`.
function E(code, message, Base, ...others) {
  const build = (Class) => function NodeError(...args) {
    let i = 0;
    const text = typeof message === 'function' ?
      Reflect.apply(message, undefined, args) :
      message.replace(/%[sd]/g, () => String(args[i++]));
    return made(`code:${Class.name}`, code, text);
  };
  const ctor = build(Base);
  for (const Other of others) ctor[Other.name] = build(Other);
  codes[code] = ctor;
}

E('ERR_BROTLI_INVALID_PARAM', '%s is not a valid Brotli parameter', RangeError);
E('ERR_BUFFER_TOO_LARGE', 'Cannot create a Buffer larger than %s bytes', RangeError);
E('ERR_CRYPTO_HASH_FINALIZED', 'Digest already called', Error);
E('ERR_CRYPTO_HASH_UPDATE_FAILED', 'Hash update failed', Error);
E('ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE', 'Invalid key object type %s, expected %s.', TypeError);
E('ERR_CRYPTO_INVALID_STATE', (operation) =>
  `Invalid state${operation === undefined ? '' : ` for operation ${operation}`}`, Error);
E('ERR_FEATURE_UNAVAILABLE_ON_PLATFORM',
  'The feature %s is unavailable on the current platform, which is being used to run Node.js',
  TypeError);
E('ERR_ILLEGAL_CONSTRUCTOR', 'Illegal constructor', TypeError);
E('ERR_INCOMPATIBLE_OPTION_PAIR',
  'Option "%s" cannot be used in combination with option "%s"', TypeError);
E('ERR_INTERNAL_ASSERTION', (message) => {
  const suffix = 'This is caused by either a bug in Node.js ' +
    'or incorrect usage of Node.js internals.\n' +
    'Please open an issue with this stack trace at ' +
    'https://github.com/nodejs/node/issues\n';
  return message === undefined ? suffix : `${message}\n${suffix}`;
}, Error);
E('ERR_INVALID_RETURN_VALUE', (input, name, value) => {
  // The `Received …` tail is `determineSpecificType`, which only the host has.
  const { message } = made('type', 'x', 'string', value);
  const type = message.slice(message.indexOf('. Received ') + '. Received '.length);
  return `Expected ${input} to be returned from the "${name}" function but got ${type}.`;
}, TypeError, RangeError);
E('ERR_INVALID_STATE', 'Invalid state: %s', Error, TypeError, RangeError);
E('ERR_INVALID_THIS', 'Value of "this" must be of type %s', TypeError);
E('ERR_METHOD_NOT_IMPLEMENTED', 'The %s method is not implemented', Error);
E('ERR_MISSING_ARGS', (...args) => {
  const wrap = (a) => (Array.isArray(a) ? a.map((n) => `"${n}"`).join(' or ') : `"${a}"`);
  const names = args.map(wrap);
  const list = names.length === 1 ? `${names[0]} argument` :
    names.length === 2 ? `${names[0]} and ${names[1]} arguments` :
      `${names.slice(0, -1).join(', ')}, and ${names[names.length - 1]} arguments`;
  return `The ${list} must be specified`;
}, TypeError);
E('ERR_MISSING_OPTION', '%s is required', TypeError);
E('ERR_MULTIPLE_CALLBACK', 'Callback called multiple times', Error);
E('ERR_SOCKET_BAD_PORT', (name, port, allowZero = true) => {
  const { message } = made('type', 'x', 'string', port);
  const received = typeof port === 'number' || typeof port === 'string' ?
    `type ${typeof port} (${typeof port === 'string' ? `'${port}'` : port})` :
    message.slice(message.indexOf('. Received ') + '. Received '.length);
  return `${name} should be ${allowZero ? '>=' : '>'} 0 and < 65536. Received ${received}.`;
}, RangeError);
E('ERR_STREAM_ALREADY_FINISHED', 'Cannot call %s after a stream was finished', Error);
E('ERR_STREAM_CANNOT_PIPE', 'Cannot pipe, not readable', Error);
E('ERR_STREAM_DESTROYED', 'Cannot call %s after a stream was destroyed', Error);
E('ERR_STREAM_ITER_MISSING_FLAG',
  'The stream/iter API requires the --experimental-stream-iter flag', TypeError);
E('ERR_STREAM_NULL_VALUES', 'May not write null values to stream', TypeError);
E('ERR_STREAM_PREMATURE_CLOSE', 'Premature close', Error);
E('ERR_STREAM_PUSH_AFTER_EOF', 'stream.push() after EOF', Error);
E('ERR_STREAM_UNABLE_TO_PIPE', 'Cannot pipe to a closed or destroyed stream', Error);
E('ERR_STREAM_UNSHIFT_AFTER_END_EVENT', 'stream.unshift() after end event', Error);
E('ERR_STREAM_WRITE_AFTER_END', 'write after end', Error, TypeError);
E('ERR_SYSTEM_ERROR', 'A system error occurred: %s', Error);
E('ERR_TRAILING_JUNK_AFTER_STREAM_END',
  'Trailing junk found after the end of the compressed stream', TypeError);
E('ERR_UNKNOWN_ENCODING', 'Unknown encoding: %s', TypeError);
E('ERR_UNKNOWN_SIGNAL', 'Unknown signal: %s', TypeError);
E('ERR_ZSTD_INVALID_PARAM', '%s is not a valid zstd parameter', RangeError);

const kTypes = [
  'string', 'function', 'number', 'object',
  // Accept 'Function' and 'Object' as alternative to the lower cased version.
  'Function', 'Object', 'boolean', 'bigint', 'symbol',
];

function formatList(array, type = 'and') {
  switch (array.length) {
    case 0: return '';
    case 1: return `${array[0]}`;
    case 2: return `${array[0]} ${type} ${array[1]}`;
    case 3: return `${array[0]}, ${array[1]}, ${type} ${array[2]}`;
    default:
      return `${array.slice(0, -1).join(', ')}, ${type} ${array[array.length - 1]}`;
  }
}

// `ERR_INVALID_ARG_TYPE`'s expected-type phrase, up to `. Received …`, which
// `nodeError('type', …)` appends.
function expectedPhrase(expected) {
  if (!Array.isArray(expected)) expected = [expected];
  let msg = '';
  const types = [];
  const instances = [];
  const other = [];
  for (const value of expected) {
    if (kTypes.includes(value)) {
      types.push(value.toLowerCase());
    } else if (/^[A-Z][a-zA-Z0-9]*$/.test(value)) {
      instances.push(value);
    } else {
      other.push(value);
    }
  }
  if (instances.length > 0) {
    const pos = types.indexOf('object');
    if (pos !== -1) {
      types.splice(pos, 1);
      instances.push('Object');
    }
  }
  if (types.length > 0) {
    msg += `${types.length > 1 ? 'one of type' : 'of type'} ${formatList(types, 'or')}`;
    if (instances.length > 0 || other.length > 0) msg += ' or ';
  }
  if (instances.length > 0) {
    msg += `an instance of ${formatList(instances, 'or')}`;
    if (other.length > 0) msg += ' or ';
  }
  if (other.length > 0) {
    if (other.length > 1) {
      msg += `one of ${formatList(other, 'or')}`;
    } else {
      if (other[0].toLowerCase() !== other[0]) msg += 'an ';
      msg += `${other[0]}`;
    }
  }
  return msg;
}

codes.ERR_INVALID_ARG_TYPE = function NodeError(name, expected, actual) {
  return made('type', name, expectedPhrase(expected), actual);
};
codes.ERR_INVALID_ARG_VALUE = function NodeError(name, value, reason) {
  return made('value', name, value, reason);
};
codes.ERR_INVALID_ARG_VALUE.RangeError = function NodeError(name, value, reason) {
  return made('value:RangeError', name, value, reason);
};
codes.ERR_OUT_OF_RANGE = function NodeError(name, range, input) {
  return typeof input === 'number' ?
    made('range', name, range, input) :
    made('code:RangeError', 'ERR_OUT_OF_RANGE',
         `The value of "${name}" is out of range. It must be ${range}. Received ${
           typeof input === 'bigint' ? `${input}n` : publicRequire('util').inspect(input)}`);
};

// The class node throws from inside `hideStackFrames`: the same error, minus the
// frames of the validator itself, which never show here.
for (const code in codes) codes[code].HideStackFramesError = codes[code];

class AbortError extends Error {
  constructor(message = 'The operation was aborted', options = undefined) {
    if (options !== undefined && typeof options !== 'object') {
      throw new codes.ERR_INVALID_ARG_TYPE('options', 'Object', options);
    }
    super(message, options);
    this.code = 'ABORT_ERR';
    this.name = 'AbortError';
  }
}

function aggregateTwoErrors(innerError, outerError) {
  if (innerError && outerError && innerError !== outerError) {
    if (Array.isArray(outerError.errors)) {
      // If `outerError` is already an `AggregateError`.
      outerError.errors.push(innerError);
      return outerError;
    }
    const err = new AggregateError([outerError, innerError], outerError.message);
    err.code = outerError.code;
    return err;
  }
  return innerError || outerError;
}

function hideStackFrames(fn) {
  fn.withoutStackTrace = fn;
  return fn;
}

builtins['internal/errors'] = () => ({
  AbortError,
  aggregateTwoErrors,
  codes,
  genericNodeError(message, props) {
    return Object.assign(new Error(message), props);
  },
  hideStackFrames,
});

builtins['internal/assert'] = () => {
  function assert(value, message) {
    if (!value) throw new codes.ERR_INTERNAL_ASSERTION(message);
  }
  assert.fail = (message) => { throw new codes.ERR_INTERNAL_ASSERTION(message); };
  return assert;
};

// ── internal/util and its neighbours ────────────────────────────────────────

const kEnumerableProperty = Object.freeze({ __proto__: null, enumerable: true });

builtins['internal/util'] = () => {
  const util = publicRequire('util');
  return {
    kEmptyObject: Object.freeze({ __proto__: null }),
    kEnumerableProperty,
    customInspectSymbol: Symbol.for('nodejs.util.inspect.custom'),
    isWindows: process.platform === 'win32',
    promisify: util.promisify,
    deprecate: util.deprecate,
    // node's `once(callback, { preserveReturnValue })`.
    once(callback, { preserveReturnValue = false } = {}) {
      let called = false;
      let returnValue;
      return function (...args) {
        if (called) return returnValue;
        called = true;
        const result = Reflect.apply(callback, this, args);
        returnValue = preserveReturnValue ? result : undefined;
        return result;
      };
    },
    assignFunctionName(name, fn, descriptor = undefined) {
      if (typeof name === 'symbol') name = `[${name.description}]`;
      return Object.defineProperty(fn, 'name', { __proto__: null, configurable: true, ...descriptor, value: name });
    },
    setOwnProperty(target, key, value) {
      return Object.defineProperty(target, key, {
        __proto__: null, configurable: true, enumerable: true, writable: true, value,
      });
    },
    normalizeEncoding(enc) {
      if (enc == null || enc === '') return 'utf8';
      const name = `${enc}`.toLowerCase();
      switch (name) {
        case 'utf8': case 'utf-8': return 'utf8';
        case 'ucs2': case 'ucs-2': case 'utf16le': case 'utf-16le': return 'utf16le';
        case 'latin1': case 'binary': return 'latin1';
        case 'base64': case 'ascii': case 'hex': case 'base64url': return name;
      }
    },
    deprecateInstantiation(target, code, ...args) {
      emitDeprecation(code,
                      `Instantiating ${target.name} without the 'new' keyword has been deprecated.`);
      return Reflect.construct(target, args);
    },
    getDeprecationWarningEmitter: (code, msg, deprecated, useEmitSync, shouldEmit = () => true) =>
      (arg) => { if (shouldEmit(arg)) emitDeprecation(code, msg); },
    encodingsMap: {},
    emitExperimentalWarning(feature) {
      if (warned.has(feature)) return;
      warned.add(feature);
      process.emitWarning(`${feature} is an experimental feature and might change at any time`,
                          'ExperimentalWarning');
    },
    // `ids` is one module id, or an object mapping each key to the id whose
    // whole export it is.
    defineLazyProperties(target, ids, keys, enumerable = true) {
      for (const key of keys) {
        const read = () => (typeof ids === 'string' ?
          requireBuiltin(ids)[key] : requireBuiltin(ids[key]));
        let value;
        let known = false;
        Object.defineProperty(target, key, {
          __proto__: null,
          configurable: true,
          enumerable,
          get() {
            if (!known) { value = read(); known = true; }
            return value;
          },
          set(v) {
            Object.defineProperty(target, key, {
              __proto__: null, configurable: true, enumerable: true, writable: true, value: v,
            });
          },
        });
      }
    },
  };
};

const warned = new Set();
function emitDeprecation(code, message) {
  if (warned.has(code)) return;
  warned.add(code);
  process.emitWarning(message, 'DeprecationWarning', code);
}

builtins['internal/util/types'] = () => {
  const { types } = publicRequire('util');
  return { ...types, isArrayBufferView: ArrayBuffer.isView };
};

builtins['internal/util/debuglog'] = () => ({ debuglog: () => () => {} });
builtins['internal/options'] = () => ({ getOptionValue: () => false });
builtins['internal/process/task_queues'] = () => ({ queueMicrotask });
builtins['internal/async_hooks'] = () => ({
  // `AsyncResource` propagation goes through the async context frame, which
  // the host attaches to every queued task; no hook ever runs here.
  enabledHooksExist: () => false,
  symbols: { owner_symbol: Symbol('owner_symbol') },
});
builtins['internal/async_context_frame'] = () => ({ current: () => undefined });
builtins['internal/abort_controller'] = () => ({ AbortController, AbortSignal });
builtins['internal/event_target'] = () => ({
  kWeakHandler: Symbol('kWeak'),
  kResistStopPropagation: Symbol('kResistStopPropagation'),
  kTrustEvent: Symbol('kTrustEvent'),
  kTarget: Symbol('kTarget'),
  kIsBeingDispatched: Symbol('kIsBeingDispatched'),
  Event,
});
builtins['internal/encoding'] = () => ({ TextDecoder, TextEncoder });
builtins['internal/blob'] = () => ({
  Blob,
  isBlob: (value) => value instanceof Blob,
});
builtins['internal/url'] = () => {
  const { fileURLToPath } = publicRequire('url');
  return {
    toPathIfFileURL: (value) =>
      (value instanceof global.URL ? fileURLToPath(value) : value),
  };
};
builtins['internal/buffer'] = () => {
  const { Buffer } = publicRequire('buffer');
  return {
    // node's `Buffer` subclass of `Uint8Array`, constructed over a view.
    FastBuffer: function FastBuffer(source, byteOffset, length) {
      return typeof source === 'object' ?
        Buffer.from(source, byteOffset, length) : Buffer.alloc(source ?? 0);
    },
  };
};

// ── internal/crypto ─────────────────────────────────────────────────────────

builtins['internal/crypto/util'] = () => {
  const { Buffer } = publicRequire('buffer');
  const { isAnyArrayBuffer } = publicRequire('util').types;
  const { validateString } = requireBuiltin('internal/validators');
  return {
    kHandle: Symbol('kHandle'),
    getCachedHashId() {},
    getHashCache() {},
    getStringOption(options, key) {
      let value;
      if (options && (value = options[key]) != null)
        validateString(value, `options.${key}`);
      return value;
    },
    getArrayBufferOrView(buffer, name, encoding) {
      if (isAnyArrayBuffer(buffer)) return buffer;
      if (typeof buffer === 'string')
        return Buffer.from(buffer, encoding === 'buffer' ? 'utf8' : encoding);
      if (!ArrayBuffer.isView(buffer)) {
        throw new codes.ERR_INVALID_ARG_TYPE(
          name, ['string', 'ArrayBuffer', 'Buffer', 'TypedArray', 'DataView'], buffer);
      }
      return buffer;
    },
  };
};

builtins['internal/crypto/keys'] = () => {
  const { isAnyArrayBuffer, isKeyObject } = publicRequire('util').types;
  const { getArrayBufferOrView } = requireBuiltin('internal/crypto/util');
  return {
    // The native handles read a KeyObject's bytes themselves.
    prepareSecretKey(key, encoding) {
      if (isKeyObject(key)) {
        if (key.type !== 'secret')
          throw new codes.ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE(key.type, 'secret');
        return key;
      }
      if (typeof key !== 'string' && !ArrayBuffer.isView(key) && !isAnyArrayBuffer(key)) {
        throw new codes.ERR_INVALID_ARG_TYPE(
          'key',
          ['string', 'ArrayBuffer', 'Buffer', 'TypedArray', 'DataView', 'KeyObject', 'CryptoKey'],
          key);
      }
      return getArrayBufferOrView(key, 'key', encoding);
    },
  };
};

// ── internal/fs ─────────────────────────────────────────────────────────────

builtins['internal/fs/promises'] = () => {
  const { FileHandle, kRef, kUnref } = bindings.file_handle();
  return { FileHandle, kRef, kUnref };
};

builtins['internal/fs/utils'] = () => {
  const { Buffer } = publicRequire('buffer');
  const { validateAbortSignal, validateInt32 } = requireBuiltin('internal/validators');
  return {
    copyObject(source) {
      const target = {};
      for (const key in source) target[key] = source[key];
      return target;
    },
    getOptions(options, defaultOptions = {}) {
      if (options == null || typeof options === 'function') return defaultOptions;
      if (typeof options === 'string') {
        options = { ...defaultOptions, encoding: options };
      } else if (typeof options !== 'object') {
        throw new codes.ERR_INVALID_ARG_TYPE('options', ['string', 'Object'], options);
      }
      const { encoding } = options;
      if (encoding && encoding !== 'buffer' && !Buffer.isEncoding(encoding)) {
        throw new codes.ERR_INVALID_ARG_VALUE('encoding', encoding, 'is invalid encoding');
      }
      if (options.signal !== undefined) validateAbortSignal(options.signal, 'options.signal');
      return options;
    },
    getValidatedFd(fd, propName = 'fd') {
      if (Object.is(fd, -0)) return 0;
      validateInt32(fd, propName, 0);
      return fd;
    },
    validatePath(path, propName = 'path') {
      if (typeof path !== 'string' && !(path instanceof Uint8Array)) {
        throw new codes.ERR_INVALID_ARG_TYPE(propName, ['string', 'Buffer', 'URL'], path);
      }
      if (path.includes(typeof path === 'string' ? '\u0000' : 0)) {
        throw new codes.ERR_INVALID_ARG_VALUE(
          propName, path, 'must be a string, Uint8Array, or URL without null bytes');
      }
    },
  };
};

return requireBuiltin;
})
