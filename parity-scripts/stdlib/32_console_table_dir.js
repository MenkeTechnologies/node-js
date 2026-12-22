// console.table is node's lib/internal/cli_table.js: cells left-justified,
// Map and Set tables keyed by iteration index, a column per key seen, cells
// inspected at depth 0 with three array items at most. console.dir honors its
// inspect options.
console.table([{ a: "longvalue", b: 1 }, { a: "x", b: 22222 }]);
console.table(["aa", "b"]);
console.table([[1, 2], [3, 4]]);
console.table(new Map([["k", { v: 1 }]]));
console.table(new Set([1, "s"]));
console.table([{ a: 1 }], ["a"]);
console.table([{ a: { x: 1, y: 2, z: 3 }, b: [1, 2, 3, 4, 5], c: { n: { m: 1 } }, d: "s" }]);
console.table({ b: { 2: "two", 1: "one", z: "zz" }, a: 5 });
console.table([{ x: 1 }, "prim", { y: 2 }], ["x"]);
console.table("str");
console.table([]);
try { console.table(5, "extra"); } catch (e) { console.log(e.code); }

console.dir({ a: { b: { c: { d: 1 } } } }, { depth: 0 });
console.dir({ a: { b: { c: { d: { e: 1 } } } } }, { depth: null });
console.dir({ b: 1, a: 2 }, { sorted: true });
console.dir({ x: 1, [require("util").inspect.custom]() { return "HOOK"; } });
