// Digests, HMACs and ciphers: incremental, streamed, authenticated, and their errors.
const c = require('crypto');
const { pipeline } = require('stream/promises');
const { Readable, Transform } = require('stream');
const t = (n, f) => { try { console.log(n, f()); } catch (e) { console.log(n, e.name, e.code, e.message); } };
const text = 'The quick brown fox jumps over the lazy dog';
for (const a of ['md5', 'sha1', 'sha224', 'sha256', 'sha384', 'sha512', 'sha512-256', 'sha512-224', 'sha3-224', 'sha3-256', 'sha3-384', 'sha3-512', 'ripemd160', 'rmd160', 'blake2b512', 'blake2s256', 'RSA-SHA256', 'SHA-256', 'sha-1']) {
  t(a, () => c.createHash(a).update(text).update('é', 'latin1').digest('hex'));
  t(a + ' hmac', () => c.createHmac(a, 'key').update(text).digest('base64url'));
}
t('hash()', () => c.hash('sha384', text));
const key = Buffer.alloc(32, 7);
const iv = Buffer.alloc(16, 9);
const algs = ['aes-128-cbc', 'aes-192-cbc', 'aes-256-cbc', 'aes-128-ctr', 'aes-256-ctr', 'aes-128-ecb', 'aes-256-ecb', 'aes-128-gcm', 'aes-192-gcm', 'aes-256-gcm', 'chacha20-poly1305'];
for (const a of algs) {
  const k = key.subarray(0, a.startsWith('aes-128') ? 16 : a.startsWith('aes-192') ? 24 : 32);
  const n = a.endsWith('ecb') ? null : /gcm|poly/.test(a) ? iv.subarray(0, 12) : iv;
  const aead = /gcm|poly/.test(a);
  t(a, () => {
    const e = c.createCipheriv(a, k, n, aead ? { authTagLength: 16 } : undefined);
    if (aead) e.setAAD(Buffer.from('aad'));
    const parts = [e.update('abc', 'utf8', 'hex'), e.update(text, 'utf8', 'hex'), e.update(text, 'utf8', 'hex'), e.final('hex')];
    const d = c.createDecipheriv(a, k, n, aead ? { authTagLength: 16 } : undefined);
    if (aead) { d.setAAD(Buffer.from('aad')); d.setAuthTag(e.getAuthTag()); }
    const back = [];
    const enc = Buffer.from(parts.join(''), 'hex');
    for (let i = 0; i < enc.length; i += 20) back.push(d.update(enc.subarray(i, i + 20), null, 'latin1'));
    back.push(d.final('latin1'));
    return [parts, back, aead && e.getAuthTag().toString('hex')];
  });
}
t('gcm iv 16', () => { const e = c.createCipheriv('aes-256-gcm', key, iv); return e.update('x', 'utf8', 'hex') + e.final('hex') + e.getAuthTag('hex').toString('hex'); });
t('gcm bad tag', () => { const d = c.createDecipheriv('aes-256-gcm', key, iv); d.setAuthTag(Buffer.alloc(16)); d.update('00', 'hex'); return d.final(); });
t('gcm no tag', () => { const d = c.createDecipheriv('aes-256-gcm', key, iv); d.update('00', 'hex'); return d.final(); });
t('early tag', () => c.createCipheriv('aes-256-gcm', key, iv).getAuthTag());
t('tag length', () => c.createDecipheriv('aes-256-gcm', key, iv).setAuthTag(Buffer.alloc(3)));
t('bad key', () => c.createCipheriv('aes-256-cbc', 'short', iv));
t('bad iv', () => c.createCipheriv('aes-256-cbc', key, 'x'));
t('empty gcm iv', () => c.createCipheriv('aes-256-gcm', key, ''));
t('unknown', () => c.createCipheriv('nope', key, iv));
t('unknown hash', () => c.createHash('nope'));
t('unknown hmac', () => c.createHmac('nope', 'k'));
t('hash type', () => c.createHash(5));
t('update type', () => c.createHash('md5').update(5));
t('hmac key', () => c.createHmac('md5'));
t('after digest', () => { const h = c.createHash('md5'); h.digest(); return h.update('x'); });
t('twice', () => { const h = c.createHash('md5'); h.digest(); return h.digest(); });
t('hmac twice', () => { const h = c.createHmac('md5', 'k'); h.digest(); return [h.digest(), h.digest('hex')]; });
t('no padding', () => { const e = c.createCipheriv('aes-128-cbc', key.subarray(16), iv).setAutoPadding(false); return [e.update(Buffer.alloc(16), null, 'hex'), e.final('hex')]; });
t('partial block', () => { const e = c.createCipheriv('aes-128-cbc', key.subarray(16), iv).setAutoPadding(false); e.update('abc'); return e.final('hex'); });
t('bad decrypt', () => { const d = c.createDecipheriv('aes-128-cbc', key.subarray(16), iv); d.update(Buffer.alloc(16)); return d.final('hex'); });
t('short final', () => { const d = c.createDecipheriv('aes-128-cbc', key.subarray(16), iv); d.update(Buffer.alloc(5)); return d.final('hex'); });
t('final twice', () => { const e = c.createCipheriv('aes-128-cbc', key.subarray(16), iv); e.final(); return e.final(); });
t('update after', () => { const e = c.createCipheriv('aes-128-cbc', key.subarray(16), iv); e.final(); return e.update('x'); });
t('copy', () => { const h = c.createHash('sha1').update('a'); const g = h.copy().update('b'); return [h.digest('hex'), g.digest('hex')]; });
const h0 = c.createHash('sha1');
console.log(h0 instanceof Transform, h0 instanceof c.Hash, h0.constructor.name, c.createHmac('md5', 'k') instanceof c.Hmac, new c.Hash('md5').digest('hex'));
(async () => {
  const h = c.createHash('sha256');
  await pipeline(Readable.from(['a', 'b']), h);
  console.log(h.digest('hex'));
  const s = Readable.from(['a', 'b']).pipe(c.createHash('md5')).setEncoding('hex');
  for await (const x of s) console.log(x);
  const w = c.createHash('md5');
  w.write('ab');
  w.end();
  w.on('readable', () => { const d = w.read(); if (d) console.log(d.toString('hex')); });
  await new Promise((r) => w.on('end', r));
  const out = [];
  await pipeline(
    Readable.from([Buffer.from(text), Buffer.from(text)]),
    c.createCipheriv('aes-256-gcm', key, iv.subarray(0, 12)),
    async function* (src) { for await (const x of src) { out.push(x.length); yield x; } },
    c.createCipheriv('aes-256-cbc', key, iv), c.createDecipheriv('aes-256-cbc', key, iv),
    c.createDecipheriv('aes-256-ctr', key, iv),
    async (src) => { let n = 0; for await (const x of src) n += x.length; console.log(out, n); });
})();
