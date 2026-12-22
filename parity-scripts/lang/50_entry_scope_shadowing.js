// The entry file's own let/const/class are its wrapper's locals: the library
// code it calls into never sees a binding named after an intrinsic.
const {Readable,pipeline,Transform}=require('stream');
Readable.from(['a','b']).map(x=>x+x).toArray().then(v=>{console.log(v);
 pipeline(Readable.from(['q']),new Transform({transform(c,e,cb){cb(null,c)}}),async s=>{for await(const c of s)console.log(String(c))},e=>{console.log(e);console.log(process,Promise,Symbol)});});
const process=1,Promise=2,Symbol=3,Object=4,Array=5,Buffer=6,queueMicrotask=7,Error=8,Uint8Array=9,Reflect=10,Function=11,AbortController=12;
