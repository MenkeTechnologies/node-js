// An invalid argument is reported by node's validators, with their code.
const { Readable, Writable, finished, pipeline, addAbortSignal } = require('stream');
const zlib = require('zlib');
const t = (label, fn) => {
  try {
    fn();
    console.log(label, 'ok');
  } catch (e) {
    console.log(label, e.name, e.code, e.message);
  }
};
t('finished', () => finished(new Readable({ read() {} }), 1));
t('pipeline', () => pipeline(Readable.from([1]), new Writable()));
t('take', () => Readable.from([1]).take(-1));
t('map', () => Readable.from([1]).map('x'));
t('concurrency', () => Readable.from([1]).map((x) => x, { concurrency: 0 }));
t('signal', () => addAbortSignal('x', new Readable()));
t('encoding', () => new Writable().setDefaultEncoding('nope'));
t('level', () => zlib.createGzip({ level: 99 }));
t('windowBits', () => zlib.createDeflate({ windowBits: 'x' }));
t('chunkSize', () => zlib.createInflate({ chunkSize: 1 }));
t('dictionary', () => zlib.deflateSync('a', { dictionary: 'x' }));
t('input', () => zlib.gzipSync());
t('callback', () => zlib.gzip('a'));
t('brotli', () => zlib.brotliCompressSync('a', { params: { 99: 1 } }));
