// A static field is defined on the class, not assigned to it.
class P {
  static set y(v) { console.log('inherited setter ran', v); }
}
class Q extends P {
  static y = 1;
  static length = 5;
  static name = 'renamed';
}
console.log(Q.y, Q.length, Q.name, Object.getOwnPropertyDescriptor(Q, 'name'));
console.log(new Q().constructor.name);
class R { static name() { return 'method'; } }
console.log(typeof R.name, R.name());
class S { static get v() { return 'getter'; } static v = 'field'; }
console.log(S.v, Object.keys(S));
class T extends Q {}
console.log(T.name, T.y);
const shared = function () { return typeof this; };
class U { static f = shared; static g = () => this.name; static ['a' + 'b'] = function () {}; }
console.log(U.f === shared, U.g(), U.ab.name);
try {
  eval('class V { static prototype = 1; }');
} catch (e) {
  console.log(e.name);
}
