// A value's own [util.inspect.custom](depth, options, inspect) hook: the
// symbol is the registered one, a string result is printed verbatim (and
// re-indented when nested), any other result is formatted in place, `this`
// means "format me normally", and `depth` counts the levels left.
const util = require("util");
console.log(util.inspect.custom === Symbol.for("nodejs.util.inspect.custom"));

class Money {
  constructor(c) { this.c = c; }
  [util.inspect.custom]() { return `Money<${this.c}>`; }
}
console.log(new Money(5));
console.log([new Money(1), { m: new Money(2) }]);
console.log(util.inspect({ a: new Money(3) }));
console.log("%o | %O", new Money(4), new Money(4));
console.log(new Map([[new Money(1), new Money(2)]]), new Set([new Money(3)]));

class Multi { [util.inspect.custom]() { return "line1\nline2"; } }
console.log({ deep: { m: new Multi() } });

class Depth {
  [util.inspect.custom](depth, options, inspect) {
    return `D(${depth},${options.depth},${typeof options.stylize},${inspect === util.inspect})`;
  }
}
console.log(new Depth(), [new Depth()], { a: { b: { c: new Depth() } } });
console.log({ a: { b: { c: { d: new Depth() } } } });
console.log(util.inspect(new Depth(), { depth: 5 }), util.inspect([new Depth()], { depth: null }));

class Replaced { [util.inspect.custom]() { return { replaced: true, n: [1, 2] }; } }
console.log(new Replaced(), [new Replaced()]);

class Self { constructor() { this.x = 1; } [util.inspect.custom]() { return this; } }
console.log(new Self());

const plain = { x: 1, [util.inspect.custom]: () => "PLAIN" };
console.log(plain, util.inspect(plain, { customInspect: false }));

class Point {
  constructor(x, y) { this.x = x; this.y = y; }
  [util.inspect.custom](d, o, i) { return `Point ${i({ x: this.x, y: this.y }, o)}`; }
}
console.log(new Point(1, 2), [new Point(3, 4)]);

// The prototype that carries the hook is not run through it.
console.log(Money.prototype);

class Thrower { [util.inspect.custom]() { throw new Error("hook threw"); } }
try { console.log(new Thrower()); } catch (e) { console.log("caught", e.message); }
