// util.promisify honors util.promisify.custom — the core callback APIs that
// carry one (setTimeout, setImmediate, child_process.exec, fs.exists) and a
// user function's own — and copies the original's name and length.
const util = require("util");
const fs = require("fs");

function f(cb) { cb(null, 1); }
f[util.promisify.custom] = () => Promise.resolve("custom");
console.log(util.promisify(f) === util.promisify(f));
console.log(typeof setTimeout[util.promisify.custom], typeof setImmediate[util.promisify.custom]);
console.log(setTimeout[util.promisify.custom] === require("timers/promises").setTimeout);

function g(a, cb) { cb(null, a, 2); }
const pg = util.promisify(g);
console.log(pg.name, pg.length, pg[util.promisify.custom] === pg);

(async () => {
  console.log(await util.promisify(f)());
  console.log("slept", await util.promisify(setTimeout)(1, "v"));
  console.log("imm", await util.promisify(setImmediate)("w"));
  console.log("g", await pg(5));
  console.log("exists", await util.promisify(fs.exists)("/"), await util.promisify(fs.exists)("/no/such/path"));
  const r = await util.promisify(require("child_process").exec)("echo hi");
  console.log(r);
  try { await util.promisify(require("child_process").exec)("exit 3"); }
  catch (e) { console.log("exec failed", e.code, JSON.stringify(e.stdout), JSON.stringify(e.stderr)); }
})();
