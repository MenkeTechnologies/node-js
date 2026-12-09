// ClassDefinitionEvaluation step 8 validates the `extends` value before the
// class exists: null passes, a non-constructor (primitive, plain object,
// arrow, generator, method, async function, namespaced static) is refused,
// and a constructor whose `prototype` is neither an object nor null (a bound
// function, or one reassigned to a number) is refused with V8's wording. The
// `prototype` read is an observable Get, so a getter on it runs exactly once.
const cases = [
  ['number', () => class extends 1 {}],
  ['undefined', () => class extends undefined {}],
  ['object', () => class extends {} {}],
  ['arrow', () => class extends (() => 1) {}],
  ['bound', () => class extends (function () {}).bind(null) {}],
  ['protoNum', () => { function F() {} F.prototype = 3; return class extends F {}; }],
  ['protoNull', () => { function F() {} F.prototype = null; return class extends F {}; }],
  ['gen', () => class extends function* () {} {}],
  ['method', () => class extends ({ m() {} }).m {}],
  ['async', () => class extends (async function () {}) {}],
  ['string', () => class extends "s" {}],
  ['symbol', () => class extends Symbol.iterator {}],
  ['named', () => { const o = { a: 1 }; return class K extends o {}; }],
  ['Math.max', () => class extends Math.max {}],
];
for (const [n, f] of cases) {
  try { const K = f(); console.log(n, 'ok', typeof K); } catch (e) { console.log(n, e.constructor.name, e.message); }
}
let reads = 0;
const G = new Proxy(function G() {}, { get(t, k) { if (k === "prototype") reads++; return Reflect.get(t, k); } });
class FromProxy extends G {}
console.log("proxy prototype reads", reads, new FromProxy() instanceof G);
const nullProto = class extends null {};
console.log(Object.getPrototypeOf(nullProto.prototype));
