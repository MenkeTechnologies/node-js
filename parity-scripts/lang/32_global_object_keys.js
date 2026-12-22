// The global object's own keys: the lazily-bound builtins are listed (only the
// enumerable ones by Object.keys/for-in), the CommonJS wrapper's locals are
// not, and `performance` is a global.
console.log(Object.keys(globalThis).filter((k) => k !== "navigator" && k !== "sessionStorage"));
const own = Object.getOwnPropertyNames(globalThis);
console.log(own.includes("Array"), own.includes("module"), own.includes("require"), own.indexOf("Object"));
console.log(own.indexOf("Object") < own.indexOf("setTimeout"), own.includes("performance"));
x1 = 5;
console.log(Object.keys(globalThis).includes("x1"), Object.keys(globalThis).includes("__filename"));
console.log(typeof performance.now(), performance === require("perf_hooks").performance);
console.log(typeof globalThis.performance, Object.hasOwn(globalThis, "performance"));
