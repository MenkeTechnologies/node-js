// `delete` of an optional chain: a `?.` that meets null/undefined anywhere on
// the spine short-circuits the whole delete to `true` without evaluating the
// rest, while a plain `.` past a short-circuit-free undefined still throws.
const o = { a: { b: 1, c: { d: 2 } }, arr: [1, 2] };
console.log(delete o?.a?.b, o.a);
console.log(delete o?.x?.y, delete o.x?.y.z, delete o?.a.c?.d, o.a);
const n = null, u = undefined, s = "";
console.log(delete n?.x, delete u?.x.y.z, delete s?.a?.b, delete o?.arr?.[0], o.arr);
function k() { console.log("evaluated"); return "q"; }
console.log(delete o?.missing?.[k()], typeof (delete o?.a));
try { delete o?.zz.b.c; } catch (e) { console.log(e.constructor.name); }
const fr = Object.freeze({ p: { q: 1 } });
console.log(delete fr?.p?.q, fr.p);
