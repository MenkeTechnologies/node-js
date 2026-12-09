// `instanceof` with a callable Proxy on the right: OrdinaryHasInstance reads
// `prototype` through the handler's `get` trap and walks the left side's
// [[GetPrototypeOf]] chain, so a forwarding proxy behaves like its target and
// a trap can substitute the prototype (or a non-object, which is a TypeError).
function G() {}
const PG = new Proxy(G, {});
console.log(new G() instanceof PG, Object.create(G.prototype) instanceof PG, new PG() instanceof G);
class K extends PG {}
const k = new K();
console.log(k instanceof K, Object.getPrototypeOf(K.prototype) === G.prototype, k instanceof G, k instanceof PG);
function F() {}
const P = new Proxy(F, { get(t, k) { return k === 'prototype' ? 3 : Reflect.get(t, k); } });
try { console.log({} instanceof P); } catch (e) { console.log(e.message); }
const P2 = new Proxy(F, { get(t, k) { return k === 'prototype' ? Array.prototype : Reflect.get(t, k); } });
console.log([] instanceof P2, {} instanceof P2, 1 instanceof P2);
try { ({}) instanceof new Proxy({}, {}); } catch (e) { console.log(e.message); }
