// Backpressure, async iteration, operators, pipeline over generators, corking,
// write errors and subclassing on node's stream classes.
const {
  Readable, Writable, Transform, Duplex, PassThrough, pipeline, addAbortSignal, compose, Stream,
} = require("stream");
const { once } = require("events");
const tick = () => new Promise((r) => setTimeout(r, 20));

(async () => {
  const counter = new Readable({
    objectMode: true,
    read() { this.n = (this.n || 0) + 1; this.push(this.n > 3 ? null : { n: this.n }); },
  });
  for await (const c of counter) console.log(c);

  const doubler = new Transform({
    objectMode: true,
    transform(c, e, cb) { this.push(c * 2); cb(null, c * 3); },
    flush(cb) { this.push("end"); cb(); },
  });
  doubler.write(1); doubler.write(2); doubler.end();
  console.log(await doubler.toArray());

  const slow = new Writable({ highWaterMark: 3, write(c, e, cb) { setImmediate(cb); } });
  console.log(slow.write("ab"), slow.write("cd"), slow.writableLength, slow.writableNeedDrain);
  await once(slow, "drain");
  console.log("drained", slow.writableLength);

  const duplex = new Duplex({
    read() { this.push("r"); this.push(null); },
    write(c, e, cb) { console.log("w", String(c)); cb(); },
    final(cb) { console.log("final"); cb(); },
  });
  duplex.end("x");
  duplex.setEncoding("utf8");
  for await (const c of duplex) console.log(c);

  const failing = new Readable({ read() { this.destroy(new Error("bad")); } });
  try { for await (const _ of failing); } catch (e) { console.log(e.message, failing.errored === e); }

  const nums = () => Readable.from([1, 2, 3, 4]);
  console.log(await nums().filter((x) => x % 2).map(async (x) => x * 10).toArray());
  console.log(await nums().reduce((a, b) => a + b, 0), await nums().take(2).toArray(),
    await nums().drop(3).toArray(), await nums().some((x) => x > 3), await nums().find((x) => x > 1));
  console.log(await compose(nums(), async function* (s) { for await (const x of s) yield x + 1; }).toArray());

  pipeline(
    Readable.from(["a", "b"]),
    async function* (s) { for await (const c of s) yield String(c).toUpperCase(); },
    async (s) => { let a = ""; for await (const c of s) a += c; return a; },
    (err, value) => console.log("pipeline", err, value));
  await tick();

  const manual = new Readable({ read() {} });
  manual.on("readable", () => { let c; while ((c = manual.read(2)) !== null) console.log("chunk", String(c)); });
  manual.on("end", () => console.log("end")).on("close", () => console.log("close"));
  manual.push("hello"); manual.push(null);
  await tick();

  pipeline(Readable.from(["a"]), new Transform({ transform(c, e, cb) { cb(new Error("tf")); } }),
    new PassThrough(), (err) => console.log("pipeline error", err.message));
  await tick();

  const corked = new Writable({ writev(chunks, cb) { console.log(chunks.map((c) => String(c.chunk))); cb(); } });
  corked.cork(); corked.write("1"); corked.write("2"); corked.uncork(); corked.end();
  const broken = new Writable({ write(c, e, cb) { cb(new Error("we")); } });
  broken.on("error", (e) => console.log("error event", e.message));
  broken.write("a", (e) => console.log("write callback", e.message));
  const ended = new Writable({ write(c, e, cb) { cb(); } });
  ended.on("error", (e) => console.log(e.code));
  ended.end(); ended.write("x");
  await tick();

  class Lines extends Transform {
    constructor() { super({ readableObjectMode: true }); this.rest = ""; }
    _transform(c, e, cb) {
      this.rest += c;
      const lines = this.rest.split("\n");
      this.rest = lines.pop();
      for (const line of lines) this.push({ line });
      cb();
    }
    _flush(cb) { if (this.rest) this.push({ line: this.rest }); cb(); }
  }
  const lines = new Lines();
  lines.end("a\nb\nc");
  for await (const x of lines) console.log(x);

  const ac = new AbortController();
  const aborted = addAbortSignal(ac.signal, new Readable({ read() {} }));
  aborted.on("error", (e) => console.log(e.name, e.code));
  ac.abort();
  await tick();
  aborted.once("data", () => {});
  console.log(new Readable({ read() {} }).once("data", () => {}).readableFlowing);
  try { new Writable().write(null); } catch (e) { console.log(e.name, e.code, e.message); }
  try { new Readable().read(); } catch (e) { console.log(e.code); }
  console.log(require("stream") === Stream, Stream.name, new PassThrough() instanceof Writable);
})();
process.on("uncaughtException", (e) => console.log("uncaught", e.code, e.message));
