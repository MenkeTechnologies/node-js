// A class constructor's [[Prototype]] is a live link, not the `extends` value
// frozen at definition: Object.setPrototypeOf re-parents statics, static and
// instance `super.x`, and the constructor `super()` calls (GetSuperConstructor).
// `extends null` leaves the constructor on Function.prototype and its
// prototype object on null, and `super()` there throws V8's "Super constructor
// … is not a constructor", naming the parent and the class.
class P { static s() { return "P"; } m() { return "P#m"; } }
class Q extends P {
  static t() { return super.s(); }
  m() { return super.m(); }
}
console.log(Object.getPrototypeOf(Q) === P, Q.s(), Q.t(), new Q().m());

const O = { s() { return "O"; } };
Object.setPrototypeOf(Q, O);
console.log(Object.getPrototypeOf(Q) === O, Q.s(), Q.t());
const q = Object.create(Q.prototype);
Object.setPrototypeOf(Q.prototype, { m() { return "X#m"; } });
console.log(q.m());

for (const proto of [O, null, () => 1, function named() {}.bind(null)]) {
  Object.setPrototypeOf(Q, proto);
  try { new Q(); console.log("constructed"); } catch (e) { console.log(e.constructor.name, e.message); }
}

class R { constructor() { this.tag = "R"; } }
class S extends P { constructor() { super(); this.own = 1; } }
Object.setPrototypeOf(S, R);
const s = new S();
console.log(s.tag, s.own, s instanceof S, s instanceof P);

class N extends null {}
console.log(Object.getPrototypeOf(N) === Function.prototype, Object.getPrototypeOf(N.prototype));
const anonymous = [class extends null {}];
const C = class extends null {};
class B2 extends null { constructor() { super(); } }
for (const K of [N, C, anonymous[0], B2]) {
  try { new K(); } catch (e) { console.log(e.constructor.name, e.message); }
}
class RN extends null { constructor() { return Object.create(RN.prototype); } }
console.log(new RN() instanceof RN);
