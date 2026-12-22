// fs.ReadStream and fs.WriteStream are real streams: piping, async iteration,
// windows, encodings, flags, back-pressure, errors and FileHandle ownership.
const fs = require('fs');
const os = require('os');
const path = require('path');
const zlib = require('zlib');
const { pipeline } = require('stream/promises');
const { Readable, Writable, Transform } = require('stream');
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'fsstream-'));
const at = (n) => path.join(dir, n);
const closed = (s) => new Promise((r) => s.on('close', r));

(async () => {
  const w = fs.createWriteStream(at('a.txt'));
  console.log(w instanceof fs.WriteStream, w instanceof Writable, w.pending, w.bytesWritten);
  for (const e of ['open', 'ready', 'finish', 'close']) w.on(e, (v) => console.log(e, typeof v));
  console.log(w.write('line one\n'), w.write(Buffer.from('line two\n')));
  w.end('line three\n', () => console.log('ended'));
  await closed(w);
  console.log(w.bytesWritten, w.pending, w.destroyed, JSON.stringify(fs.readFileSync(at('a.txt'), 'utf8')));

  const r = fs.createReadStream(at('a.txt'), { encoding: 'utf8', highWaterMark: 8 });
  const parts = [];
  for await (const c of r) parts.push(c);
  console.log(parts, r.bytesRead, r instanceof Readable, r.path === at('a.txt'));

  let s = '';
  for await (const c of fs.createReadStream(at('a.txt'), { start: 5, end: 7 })) s += c;
  console.log(s);

  await pipeline(fs.createReadStream(at('a.txt')), zlib.createGzip(), fs.createWriteStream(at('a.gz')));
  await pipeline(
    fs.createReadStream(at('a.gz')), zlib.createGunzip(),
    new Transform({ transform(c, e, cb) { cb(null, String(c).toUpperCase()); } }),
    fs.createWriteStream(at('b.txt')));
  console.log(fs.readFileSync(at('b.txt'), 'utf8'));

  const app = fs.createWriteStream(at('b.txt'), { flags: 'a' });
  app.end('tail');
  await closed(app);
  const patch = fs.createWriteStream(at('b.txt'), { flags: 'r+', start: 5 });
  patch.end('1');
  await closed(patch);
  console.log(fs.readFileSync(at('b.txt'), 'utf8'));

  const big = fs.createWriteStream(at('big'), { highWaterMark: 1024 });
  let drains = 0;
  for (let i = 0; i < 20; i++) {
    if (!big.write(Buffer.alloc(700, i))) {
      await new Promise((ok) => big.once('drain', ok));
      drains++;
    }
  }
  big.end();
  await closed(big);
  console.log(drains, fs.statSync(at('big')).size);

  const missing = fs.createReadStream(at('missing'));
  missing.on('error', (e) => console.log(e.code, e.syscall));
  await closed(missing);
  await pipeline(fs.createReadStream(at('missing')), new Writable()).catch((e) => console.log('pipeline', e.code));

  const early = fs.createReadStream(at('big'), { highWaterMark: 100 });
  for await (const c of early) { console.log(c.length); break; }
  console.log(early.destroyed);

  const h = await fs.promises.open(at('a.txt'));
  h.on('close', () => console.log('handle closed'));
  let t = '';
  for await (const c of h.createReadStream({ encoding: 'latin1' })) t += c;
  console.log(t.length, h.fd);
  for (const bad of [[1], [at('a.txt'), { start: 5, end: 1 }], [at('a.txt'), { start: 'x' }], [at('a.txt'), 'nope']]) {
    try { fs.createReadStream(...bad); } catch (e) { console.log(e.code, e.message); }
  }
  fs.rmSync(dir, { recursive: true });
})();
