// readable.pipe forwards every chunk and ends the destination (unless
// `end: false`), so `finish`, stream.pipeline's callback and the
// stream/promises forms all complete. stream.finished on a writable fires.
const { Readable, Writable, PassThrough, Transform, pipeline, finished } = require("stream");
const sp = require("stream/promises");
const util = require("util");

const sink = (out) => new Writable({ write(c, e, cb) { out.push(String(c)); cb(); } });
const done = (w) => new Promise((resolve) => w.on("finish", resolve));

(async () => {
  let out = [];
  let w = sink(out);
  w.on("pipe", () => console.log("pipe event"));
  Readable.from(["a", "b"]).pipe(w);
  await done(w);
  console.log("from", out);

  out = []; w = sink(out);
  const r = new Readable({ read() {} });
  r.pipe(w);
  r.push("x"); r.push("y"); r.push(null);
  await done(w);
  console.log("pushed", out);

  out = []; w = sink(out);
  const pre = new Readable({ read() {} });
  pre.push("early"); pre.push(null);
  pre.pipe(w);
  await done(w);
  console.log("already ended", out);

  out = []; w = sink(out);
  const upper = new Transform({ transform(c, e, cb) { cb(null, String(c).toUpperCase()); } });
  Readable.from(["m", "n"]).pipe(upper).pipe(w);
  await done(w);
  console.log("chained", out);

  out = []; w = sink(out);
  Readable.from(["q"]).pipe(w, { end: false });
  await new Promise((resolve) => setTimeout(resolve, 5));
  console.log("end:false", out, w.writable);

  out = [];
  await new Promise((resolve) => pipeline(Readable.from(["p1", "p2"]), new PassThrough(), sink(out), (err) => {
    console.log("pipeline cb", err, out); resolve();
  }));

  out = [];
  const p = sp.pipeline(Readable.from(["z"]), sink(out));
  console.log("promise?", p instanceof Promise);
  console.log("stream/promises", await p, out);

  out = [];
  await util.promisify(pipeline)(Readable.from(["c"]), new PassThrough(), sink(out));
  console.log("promisified pipeline", out);

  const fw = new Writable({ write(c, e, cb) { cb(); } });
  finished(fw, (err) => console.log("finished cb", err));
  finished(fw, (err) => console.log("second finished cb", err));
  console.log("writable before end", fw.writable);
  fw.end("last");
  await done(fw);
  const rr = Readable.from(["y"]); rr.resume();
  console.log("sp.finished", await sp.finished(rr));
})();

// `end`'s callback and `finish` arrive on a later tick, after the caller has
// attached its listeners; a function in the chunk slot is the callback.
const lw = new Writable({ write(c, e, cb) { console.log("write", String(c)); cb(); } });
lw.end("tail", () => console.log("end cb"));
console.log("after end, writable:", lw.writable);
lw.on("finish", () => console.log("finish listener attached after end"));
const cw = new Writable({ write(c, e, cb) { cb(); } });
cw.end(() => console.log("callback-only end"));
cw.end(() => console.log("second end callback"));
