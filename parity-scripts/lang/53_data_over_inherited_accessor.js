// An own data property shadows an accessor further up the chain (memoizing getters).
{
const P = { get x() { return 'acc'; }, set x(v) {} };
const a = Object.create(P); Object.defineProperty(a, 'x', { value: 1, writable: true, enumerable: true, configurable: true }); console.log(a.x);
function F() {} Object.defineProperty(F.prototype, 'x', { get() { return 'acc'; }, configurable: true });
const b = new F(); Object.defineProperty(b, 'x', { value: 1 }); console.log(b.x);
function G() {} Object.defineProperty(G.prototype, 'x', { get() { return 'acc'; }, set(v) { Object.defineProperty(this, 'x', { value: v, writable: true }); } });
const c = new G(); c.x = 2; console.log(c.x); c.x = 3; console.log(c.x);
class K { get x() { return 'acc'; } } const d = new K(); Object.defineProperty(d, 'x', { value: 1 }); console.log(d.x, d['x'], Reflect.get(d, 'x'), 'x' in d, { ...d }.x);
}
let n = 0;
function L() {}
Object.defineProperties(L.prototype, { x: { __proto__: null, configurable: true, enumerable: true,
  get() { if (n++ > 3) return 'loop'; init.call(this); return this.x; },
  set(v) { Object.defineProperty(this, 'x', { __proto__: null, value: v, enumerable: true, configurable: true, writable: true }); } } });
function init() { this.x = 5; }
const a = new L(); a.x = 3; console.log(a.x, Object.keys(a), n);
const b = new L(); console.log(b.x, n, Object.keys(b));
const EE = require('events');
Object.setPrototypeOf(L.prototype, EE.prototype);
const c = new L(); console.log(c.x, n);
const d = new L(); d.y = 1; d.x?.z; console.log(d.x, n);
const { Transform } = require('stream');
Object.setPrototypeOf(L.prototype, Transform.prototype);
n = 0;
const e = new L(); EE.call(e); console.log(e.x, n);
