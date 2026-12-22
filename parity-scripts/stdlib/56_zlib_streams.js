// zlib as streams: pipelines, flush, params, errors and split zstd frames.
const z=require('zlib'),{pipeline,Readable}=require('stream'),{promisify}=require('util');const log=console.log;
(async()=>{
 const big=Buffer.from('The quick brown fox. '.repeat(20000));
 for (const [c,d] of [['createGzip','createGunzip'],['createDeflate','createInflate'],['createDeflateRaw','createInflateRaw'],['createBrotliCompress','createBrotliDecompress'],['createZstdCompress','createZstdDecompress'],['createGzip','createUnzip']]){
  const comp=z[c](),de=z[d]();const out=[];let n=0;
  await new Promise((r,j)=>{const p=pipeline(Readable.from([big.subarray(0,1000),big.subarray(1000,70001),big.subarray(70001)]),comp,de,e=>e?j(e):r());p.on('data',x=>{n++;out.push(x)})});
  log(c,Buffer.concat(out).equals(big),n,comp.bytesWritten,de.constructor.name);
 }
 const g=z.createGzip({level:9});g.on('data',c=>log('data',c.length));g.on('end',()=>log('end'));g.on('close',()=>log('close'));g.write('abc');g.flush(()=>{log('flushed');g.end('def')});
 await new Promise(r=>g.on('close',r));
 const bad=z.createGunzip();bad.on('error',e=>log('err',e.code,e.errno,e.message));bad.on('close',()=>log('bad close'));bad.end('not gzip');await new Promise(r=>bad.on('close',r));
 log((await promisify(z.gunzip)(await promisify(z.gzip)('hi'))).toString());
 z.gunzip(Buffer.from("zz"),(e,b)=>log(e.message,b));
 try{z.gzipSync()}catch(e){log(e.message)} try{z.gzipSync('a',{level:99})}catch(e){log(e.message)} try{z.gzip('a')}catch(e){log(e.message)}
 const df=z.createDeflate({level:1});const o=[];df.on('data',c=>o.push(c));df.write('aaaa');df.params(9,z.constants.Z_DEFAULT_STRATEGY,()=>{df.end('bbbb')});await new Promise(r=>df.on('end',r));log(Buffer.concat(o).toString('hex'));
 log(z.codes.Z_DATA_ERROR,z.codes['-3'],z.Z_BEST_SPEED,typeof z.constants);
 log(z.createGzip() instanceof require('stream').Transform, z.Gzip.name, z.gzipSync.name);
 log(z.gzipSync('a',{info:true}).engine.constructor.name);
 await splitFrames();
})();

const a=z.zstdCompressSync('abc'),b=z.zstdCompressSync('def');
const run=(n,o,...cs)=>new Promise(r=>{const d=z.createZstdDecompress(o);let s='';d.on('data',c=>s+=c);d.on('error',e=>{console.log(n,s,e.code);r()});d.on('end',()=>{console.log(n,s,'end');r()});for(const c of cs)d.write(c);d.end()});
async function splitFrames(){await run('two',{},a,b);await run('split',{},a,b.subarray(0,2),b.subarray(2));await run('split5',{},a,b.subarray(0,5),b.subarray(5));await run('junk',{},a,Buffer.from('xx'));await run('junk8',{},a,Buffer.from('xxxxxxxx'));await run('junkR',{rejectGarbageAfterEnd:true},a,Buffer.from('xxxxxxxx'));await run('trunc',{},a,b.subarray(0,8));await run('trunc2',{},a,b.subarray(0,2));await run('empty',{});await run('onlytrunc',{},a.subarray(0,3));await run('join2',{},Buffer.concat([a,b.subarray(0,2)]),b.subarray(2))}
