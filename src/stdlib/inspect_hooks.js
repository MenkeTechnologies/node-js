// The `[util.inspect.custom]` methods of node v26.15.1's web classes, keyed by
// the native tag of the instances they print. The classes are native here, so
// the render looks a hook up by tag instead of on the prototype; the bodies
// are node's (`lib/internal/{url,abort_controller,event_target,encoding,blob,
// file}.js` and undici's `Headers`/`Response`/`Request`).
//
// `Object`, `inspect` and the rest are parameters so that a program's own
// top-level bindings cannot stand in for them. `headersEntries(headers)` is the
// header list under the names it was given.
(function (global, inspect, formatWithOptions, headersEntries) {
'use strict';
const { Object, Number } = global;

const shallower = (options) => Object.assign({}, options, {
  depth: options.depth == null ? null : options.depth - 1,
});

// abort_controller.js `customInspect`.
function customInspect(self, obj, depth, options) {
  if (depth < 0) return self;
  return `${self.constructor.name} ${inspect(obj, shallower(options))}`;
}

// event_target.js.
function inspectEvent(name, fields, depth, options) {
  if (depth < 0) return name;
  const opts = Object.assign({}, options, {
    depth: Number.isInteger(options.depth) ? options.depth - 1 : options.depth,
  });
  return `${name} ${inspect(fields, opts)}`;
}

function event(depth, options) {
  return inspectEvent(this.constructor.name, {
    type: this.type,
    defaultPrevented: this.defaultPrevented,
    cancelable: this.cancelable,
    timeStamp: this.timeStamp,
  }, depth, options);
}

function body(name, keys) {
  return function(depth, options) {
    const opts = { ...options };
    if (opts.depth === null) opts.depth = 2;
    const properties = {};
    for (const key of keys) {
      if (key in this) properties[key] = this[key];
    }
    return `${name} ${formatWithOptions(opts, properties)}`;
  };
}

return {
  __proto__: null,
  URL(depth, opts) {
    if (typeof depth === 'number' && depth < 0) return this;
    const { constructor } = this;
    return `${constructor.name} ${inspect({
      href: this.href,
      origin: this.origin,
      protocol: this.protocol,
      username: this.username,
      password: this.password,
      host: this.host,
      hostname: this.hostname,
      port: this.port,
      pathname: this.pathname,
      search: this.search,
      searchParams: this.searchParams,
      hash: this.hash,
    }, opts)}`;
  },
  URLSearchParams(recurseTimes, ctx) {
    if (typeof recurseTimes === 'number' && recurseTimes < 0) {
      return ctx.stylize('[Object]', 'special');
    }
    const separator = ', ';
    const innerOpts = { ...ctx };
    if (recurseTimes !== null) innerOpts.depth = recurseTimes - 1;
    const output = [];
    for (const { 0: key, 1: value } of this.entries()) {
      output.push(`${inspect(key, innerOpts)} => ${inspect(value, innerOpts)}`);
    }
    let length = -separator.length;
    for (const entry of output) length += entry.length + separator.length;
    const { name } = this.constructor;
    if (length > ctx.breakLength) return `${name} {\n  ${output.join(',\n  ')} }`;
    if (output.length) return `${name} { ${output.join(separator)} }`;
    return `${name} {}`;
  },
  Headers(depth, options) {
    const opts = { ...options };
    opts.depth ??= depth;
    return `Headers ${formatWithOptions(opts, headersEntries(this))}`;
  },
  AbortController(depth, options) {
    return customInspect(this, { signal: this.signal }, depth, options);
  },
  AbortSignal(depth, options) {
    return customInspect(this, { aborted: this.aborted }, depth, options);
  },
  Event: event,
  CustomEvent: event,
  EventTarget(depth, options) {
    return inspectEvent(this.constructor.name, {}, depth, options);
  },
  TextEncoder(depth, opts) {
    if (typeof depth === 'number' && depth < 0) return this;
    // node leaves the constructor off its own class here: `{ encoding: … }`.
    return inspect({ encoding: this.encoding }, opts);
  },
  TextDecoder(depth) {
    if (typeof depth === 'number' && depth < 0) return this;
    const { constructor } = this;
    return `${constructor.name} ${inspect({
      encoding: this.encoding,
      fatal: this.fatal,
      ignoreBOM: this.ignoreBOM,
    })}`;
  },
  Blob(depth, options) {
    if (depth < 0) return this;
    return `Blob ${inspect({ size: this.size, type: this.type }, shallower(options))}`;
  },
  File(depth, options) {
    if (depth < 0) return this;
    return `File ${inspect({
      size: this.size,
      type: this.type,
      name: this.name,
      lastModified: this.lastModified,
    }, shallower(options))}`;
  },
  Response: body('Response', [
    'status', 'statusText', 'headers', 'body', 'bodyUsed', 'ok', 'redirected', 'type', 'url',
  ]),
};
})
